// Connects WinFsp with the Rust code: answers what Windows asks about files.
#include <winfsp/winfsp.h>
#include <sddl.h>
#include <stdint.h>
#include <stdio.h>
extern UINT32 resolve(const WCHAR *,size_t);
extern int describe(UINT32,UINT64 *);
extern int entries(UINT32,void *,int (*)(void *,UINT32,const char *));
extern int fetch(UINT32,void *,size_t,UINT64);
extern void space(UINT64 *);
extern int unchanged(void);
static PSECURITY_DESCRIPTOR sd;
static int writable,shared;
static WCHAR title[33];
// A negative count closes the gate while the dispatcher drains for USB eject.
static volatile LONG readers;
static int begin_read(void){
    LONG n;
    do {
        n=InterlockedCompareExchange(&readers,0,0);
        if(n<0)return 0;
    } while(InterlockedCompareExchange(&readers,n+1,n)!=n);
    return 1;
}
// x64 opaque context: low 32 bits are the CNID. Keep the reader reference
// until cleanup even if a replace has already removed the catalog entry.
#define READER_REF ((UINT_PTR)1 << 32)
static void release_read(FSP_FILE_SYSTEM *fs,PVOID ctx,PWSTR path,ULONG flags){
    if((UINT_PTR)ctx & READER_REF)InterlockedDecrement(&readers);
}
extern UINT32 change(UINT32,UINT32,const WCHAR *,size_t,UINT32,UINT64,const BYTE *,UINT32,UINT32 *);
#define OBJECT_ID32(ctx) ((UINT32)(UINT_PTR)(ctx))

static NTSTATUS volume(FSP_FILE_SYSTEM *fs,FSP_FSCTL_VOLUME_INFO *out){
    UINT64 v[3];
    space(v);
    out->TotalSize=v[0]*v[1];
    out->FreeSize=v[0]*v[2];
    out->VolumeLabelLength=(UINT16)(wcslen(title)*2);
    memcpy(out->VolumeLabel,title,out->VolumeLabelLength);
    return STATUS_SUCCESS;
}
static UINT64 timestamp(UINT64 seconds){
    return (seconds+11644473600ULL)*10000000ULL;
}
static NTSTATUS info(FSP_FILE_SYSTEM *fs,PVOID ctx,FSP_FSCTL_FILE_INFO *out){
    UINT64 v[6];
    if(!describe((UINT32)(UINT_PTR)ctx,v)) return STATUS_OBJECT_NAME_NOT_FOUND;
    memset(out,0,sizeof *out);
    out->FileAttributes=v[0]&1?FILE_ATTRIBUTE_DIRECTORY:(writable&&!(v[0]&2)?FILE_ATTRIBUTE_NORMAL:FILE_ATTRIBUTE_READONLY);
    out->FileSize=v[1];
    out->IndexNumber=v[2];
    out->CreationTime=timestamp(v[3]);
    out->LastWriteTime=out->LastAccessTime=out->ChangeTime=timestamp(v[4]);
    out->AllocationSize=v[5]*512;
    return STATUS_SUCCESS;
}
static NTSTATUS security(FSP_FILE_SYSTEM *fs,PVOID ctx,PSECURITY_DESCRIPTOR buf,SIZE_T *len){
    if(len){
        SIZE_T n=GetSecurityDescriptorLength(sd),avail=*len;
        *len=n;
        if(n>avail || !buf) return STATUS_BUFFER_OVERFLOW;
        memcpy(buf,sd,n);
    }
    return STATUS_SUCCESS;
}
static NTSTATUS byname(FSP_FILE_SYSTEM *fs,PWSTR path,PUINT32 attrs,PSECURITY_DESCRIPTOR buf,SIZE_T *len){
    FSP_FSCTL_FILE_INFO f;
    PVOID ctx=(PVOID)(UINT_PTR)resolve(path,wcslen(path));
    NTSTATUS rc=info(fs,ctx,&f);
    if(!NT_SUCCESS(rc)) return rc;
    if(attrs) *attrs=f.FileAttributes;
    return security(fs,ctx,buf,len);
}
static NTSTATUS open_file(FSP_FILE_SYSTEM *fs,PWSTR path,UINT32 opts,UINT32 access,PVOID *ctx,FSP_FSCTL_FILE_INFO *out){
    if(!writable && access & (FILE_WRITE_DATA|FILE_APPEND_DATA|FILE_WRITE_EA|FILE_WRITE_ATTRIBUTES|DELETE|FILE_DELETE_CHILD|WRITE_DAC|WRITE_OWNER))
        return STATUS_MEDIA_WRITE_PROTECTED;
    *ctx=(PVOID)(UINT_PTR)resolve(path,wcslen(path));
    NTSTATUS rc=info(fs,*ctx,out);
    // Explorer can retain directory watches after closing a window. Only
    // regular files need a data-reader reference during eject.
    if(NT_SUCCESS(rc) && !(out->FileAttributes & FILE_ATTRIBUTE_DIRECTORY)){
        if(!begin_read())return STATUS_DEVICE_NOT_READY;
        if(writable)change(9,OBJECT_ID32(*ctx),NULL,0,0,0,NULL,0,NULL);
        *ctx=(PVOID)((UINT_PTR)*ctx | READER_REF);
    }
    return rc;
}
static NTSTATUS read_file(FSP_FILE_SYSTEM *fs,PVOID ctx,PVOID buf,UINT64 off,ULONG len,PULONG used){
    int n=fetch((UINT32)(UINT_PTR)ctx,buf,len,off);
    if(n<0) return STATUS_IO_DEVICE_ERROR;
    *used=n;
    return n||!len?STATUS_SUCCESS:STATUS_END_OF_FILE;
}
struct listing {PWSTR marker; PVOID buf; ULONG len; PULONG used;};
static int emit(void *opaque,UINT32 id,const char *name){
    struct listing *l=opaque;
    __declspec(align(8)) BYTE data[sizeof(FSP_FSCTL_DIR_INFO)+512]={0};
    FSP_FSCTL_DIR_INFO *d=(void*)data;
    int n=MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,name,-1,d->FileNameBuf,256);
    if(!n) return -1;
    if(l->marker){
        if(!wcscmp(l->marker,d->FileNameBuf)) l->marker=NULL;
        return 0;
    }
    d->Size=(UINT16)(sizeof(*d)+(n-1)*2);
    if(!NT_SUCCESS(info(NULL,(PVOID)(UINT_PTR)id,&d->FileInfo))) return -1;
    return FspFileSystemAddDirInfo(d,l->buf,l->len,l->used)?0:1;
}
static NTSTATUS list_dir(FSP_FILE_SYSTEM *fs,PVOID ctx,PWSTR pattern,PWSTR marker,PVOID buf,ULONG len,PULONG used){
    struct listing l={marker,buf,len,used};
    *used=0;
    int rc=entries((UINT32)(UINT_PTR)ctx,&l,emit);
    if(rc<0) return STATUS_IO_DEVICE_ERROR;
    if(!rc) FspFileSystemAddDirInfo(NULL,buf,len,used);
    return STATUS_SUCCESS;
}
static int make_sd(void){
    // The service runs as SYSTEM. Everybody at this PC may use the drive, as with
    // any other external drive without Windows permissions.
    if(shared)return ConvertStringSecurityDescriptorToSecurityDescriptorW(
        writable?L"O:SYG:SYD:P(A;;FA;;;WD)":L"O:SYG:SYD:P(A;;FRFX;;;WD)",SDDL_REVISION_1,&sd,NULL);
    HANDLE token;
    DWORD size;
    __declspec(align(8)) BYTE data[1024];
    LPWSTR sid;
    WCHAR sddl[512];
    if(!OpenProcessToken(GetCurrentProcess(),TOKEN_QUERY,&token)) return 0;
    int ok=GetTokenInformation(token,TokenUser,data,sizeof data,&size);
    CloseHandle(token);
    if(!ok || !ConvertSidToStringSidW(((TOKEN_USER *)data)->User.Sid,&sid)) return 0;
    swprintf_s(sddl,512,writable?L"O:%lsG:SYD:P(A;;FA;;;%ls)(A;;FRFX;;;SY)":L"O:%lsG:SYD:P(A;;FRFX;;;%ls)(A;;FRFX;;;SY)",sid,sid);
    LocalFree(sid);
    return ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl,SDDL_REVISION_1,&sd,NULL);
}
static NTSTATUS create_file(FSP_FILE_SYSTEM *fs,PWSTR path,UINT32 opts,UINT32 access,UINT32 attrs,PSECURITY_DESCRIPTOR sd0,UINT64 size,PVOID *ctx,FSP_FSCTL_FILE_INFO *out){
    if(!writable)return STATUS_MEDIA_WRITE_PROTECTED;
    if(!begin_read())return STATUS_DEVICE_NOT_READY;
    UINT32 id;
    NTSTATUS rc=change(1,0,path,wcslen(path),opts&FILE_DIRECTORY_FILE,size,NULL,0,&id);
    if(NT_SUCCESS(rc)){
        *ctx=(PVOID)(UINT_PTR)id;
        rc=info(fs,*ctx,out);
    }
    if((!NT_SUCCESS(rc) || (out->FileAttributes & FILE_ATTRIBUTE_DIRECTORY)))InterlockedDecrement(&readers);
    else{
        change(9,id,NULL,0,0,0,NULL,0,NULL);
        *ctx=(PVOID)((UINT_PTR)*ctx | READER_REF);
    }
    return rc;
}
static NTSTATUS overwrite_file(FSP_FILE_SYSTEM *fs,PVOID ctx,UINT32 attrs,BOOLEAN replace,UINT64 size,FSP_FSCTL_FILE_INFO *out){
    if(!writable)return STATUS_MEDIA_WRITE_PROTECTED;
    NTSTATUS rc=change(3,OBJECT_ID32(ctx),NULL,0,0,0,NULL,0,NULL);
    return NT_SUCCESS(rc)?info(fs,ctx,out):rc;
}
static NTSTATUS write_file(FSP_FILE_SYSTEM *fs,PVOID ctx,PVOID buf,UINT64 off,ULONG len,BOOLEAN append,BOOLEAN constrained,PULONG used,FSP_FSCTL_FILE_INFO *out){
    UINT32 n=0;
    NTSTATUS rc=change(2,OBJECT_ID32(ctx),NULL,0,(append?1:0)|(constrained?2:0),off,buf,len,&n);
    *used=n;
    return NT_SUCCESS(rc)?info(fs,ctx,out):rc;
}
static NTSTATUS resize_file(FSP_FILE_SYSTEM *fs,PVOID ctx,UINT64 size,BOOLEAN alloc,FSP_FSCTL_FILE_INFO *out){
    NTSTATUS rc=change(3,OBJECT_ID32(ctx),NULL,0,alloc,size,NULL,0,NULL);
    return NT_SUCCESS(rc)?info(fs,ctx,out):rc;
}
static NTSTATUS can_delete(FSP_FILE_SYSTEM *fs,PVOID ctx,PWSTR name){
    return change(4,OBJECT_ID32(ctx),NULL,0,0,0,NULL,0,NULL);
}
static void cleanup_file(FSP_FILE_SYSTEM *fs,PVOID ctx,PWSTR path,ULONG flags){
    if(flags&FspCleanupDelete)change(5,OBJECT_ID32(ctx),NULL,0,0,0,NULL,0,NULL);
    if((UINT_PTR)ctx & READER_REF)change(8,OBJECT_ID32(ctx),NULL,0,0,0,NULL,0,NULL);
    release_read(fs,ctx,path,flags);
}
static NTSTATUS move_file(FSP_FILE_SYSTEM *fs,PVOID ctx,PWSTR path,PWSTR dest,BOOLEAN replace){
    return change(6,OBJECT_ID32(ctx),dest,wcslen(dest),replace,0,NULL,0,NULL);
}
extern UINT32 set_times(UINT32,UINT64,UINT64);
static NTSTATUS basic_file(FSP_FILE_SYSTEM *fs,PVOID ctx,UINT32 attrs,UINT64 created,
    UINT64 accessed,UINT64 modified,UINT64 changed,FSP_FSCTL_FILE_INFO *out){
    // Hidden, system and similar marks have no place here. Refusing them would make
    // Explorer fail to copy such files.
    NTSTATUS rc=set_times(OBJECT_ID32(ctx),created,modified);
    return NT_SUCCESS(rc)?info(fs,ctx,out):rc;
}
static NTSTATUS flush_file(FSP_FILE_SYSTEM *fs,PVOID ctx,FSP_FSCTL_FILE_INFO *out){
    NTSTATUS rc=change(7,OBJECT_ID32(ctx),NULL,0,0,0,NULL,0,NULL);
    return NT_SUCCESS(rc)&&ctx&&out?info(fs,ctx,out):rc;
}
static NTSTATUS create_fs(FSP_FILE_SYSTEM **fs);
// Serve one volume for the service. Events in order: stop, parent gone, eject, save.
// tell(1): files are open, tell(2): saving failed, tell(3): ready, tell(4): saved.
int serve_volume(int write,unsigned char letter,int global,const WCHAR *label,const WCHAR *events,DWORD parent,void (*tell)(int)){
    WCHAR point[]=L"\\\\.\\H:",name[128];
    HANDLE wait[4];
    FSP_FILE_SYSTEM *fs;
    writable=write;
    shared=global;
    wcsncpy_s(title,33,label[0]?label:L"HFS+",_TRUNCATE);
    point[4]=letter;
    swprintf_s(name,128,L"%ls-stop",events);
    wait[0]=OpenEventW(SYNCHRONIZE,FALSE,name);
    wait[1]=OpenProcess(SYNCHRONIZE,FALSE,parent);
    swprintf_s(name,128,L"%ls-eject",events);
    wait[2]=OpenEventW(SYNCHRONIZE,FALSE,name);
    swprintf_s(name,128,L"%ls-save",events);
    wait[3]=OpenEventW(SYNCHRONIZE,FALSE,name);
    if(!wait[0]||!wait[1]||!wait[2]||!wait[3])return -1;
    NTSTATUS rc=create_fs(&fs);
    if(!NT_SUCCESS(rc))return rc;
    rc=FspFileSystemSetMountPoint(fs,global?point:point+4);
    if(NT_SUCCESS(rc))rc=FspFileSystemStartDispatcher(fs,0);
    if(NT_SUCCESS(rc)){
        ULONGLONG interval=2000,next=GetTickCount64()+interval;
        tell(3);
        for(;;){
            DWORD w=WaitForMultipleObjects(4,wait,FALSE,write?200:INFINITE);
            if(w==WAIT_TIMEOUT){
                if(GetTickCount64()<next)continue;
                ULONGLONG begun=GetTickCount64();
                NTSTATUS saved=change(7,0,NULL,0,0,0,NULL,0,NULL);
                ULONGLONG now=GetTickCount64();
                // On a large volume a save takes longer. Leave time for other work.
                interval=(now-begun)*10;
                if(interval<2000)interval=2000;
                if(interval>120000)interval=120000;
                next=now+interval;
                if(saved==STATUS_IO_DEVICE_ERROR){rc=saved;break;}
                if(!NT_SUCCESS(saved))tell(2);
            }else if(w==WAIT_OBJECT_0+2){
                if(InterlockedCompareExchange(&readers,-1,0)!=0){tell(1);continue;}
                if(!write)break;
                NTSTATUS saved=change(7,0,NULL,0,0,0,NULL,0,NULL);
                if(NT_SUCCESS(saved))break;
                if(saved==STATUS_IO_DEVICE_ERROR){rc=saved;break;}
                InterlockedExchange(&readers,0);
                tell(2);
            }else if(w==WAIT_OBJECT_0+3){
                NTSTATUS saved=write?change(7,0,NULL,0,0,0,NULL,0,NULL):unchanged()?STATUS_SUCCESS:STATUS_IO_DEVICE_ERROR;
                if(saved==STATUS_IO_DEVICE_ERROR){rc=saved;break;}
                tell(NT_SUCCESS(saved)?4:2);
            }else break;
        }
        FspFileSystemStopDispatcher(fs);
    }
    FspFileSystemDelete(fs);
    LocalFree(sd);
    return rc;
}
int load_winfsp(void){return FspLoad(NULL);}
static NTSTATUS create_fs(FSP_FILE_SYSTEM **fs){
    FSP_FSCTL_VOLUME_PARAMS p={0};
    static FSP_FILE_SYSTEM_INTERFACE ops;
    if(!make_sd()) return -1;
    p.VolumeSerialNumber=GetCurrentProcessId();
    p.SectorSize=512;
    p.SectorsPerAllocationUnit=8;
    p.MaxComponentLength=255;
    p.FileInfoTimeout=1000;
    p.CasePreservedNames=1;
    p.UnicodeOnDisk=1;
    p.PersistentAcls=1;
    p.ReadOnlyVolume=!writable;
    wcscpy_s(p.FileSystemName,16,L"HFSPlus");
    ops.GetVolumeInfo=volume;
    ops.GetSecurityByName=byname;
    ops.GetSecurity=security;
    ops.Open=open_file; ops.Create=create_file; ops.Overwrite=overwrite_file;
    ops.GetFileInfo=info;
    ops.Read=read_file;
    ops.ReadDirectory=list_dir;
    if(!writable)ops.Cleanup=release_read;
    if(writable){
        ops.Write=write_file;
        ops.SetBasicInfo=basic_file;
        ops.SetFileSize=resize_file;
        ops.Rename=move_file;
        ops.CanDelete=can_delete;
        ops.Cleanup=cleanup_file;
        ops.Flush=flush_file;
    }
    return FspFileSystemCreate(L"" FSP_FSCTL_DISK_DEVICE_NAME,&p,&ops,fs);
}
