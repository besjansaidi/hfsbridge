// Windows side of the service: disks, eject, pipe, service control. No HFS+ logic.
#include <windows.h>
#include <winioctl.h>
#include <initguid.h>
#include <setupapi.h>
#include <devpkey.h>
#include <cfgmgr32.h>
#include <sddl.h>
#include <stdint.h>
#include <stdio.h>
#pragma comment(lib,"setupapi")
#pragma comment(lib,"cfgmgr32")
#pragma comment(lib,"advapi32")
#pragma comment(lib,"shell32")

// Layouts shared with service.rs.
struct disk_id{UINT64 arrived;UINT32 number;WCHAR path[300];WCHAR instance[300];};
struct disk_part{UINT64 start,size;UINT32 kind,pad;};
struct disk_shape{UINT64 size;UINT32 sector,count;struct disk_part part[64];};

int find_disks(struct disk_id *out,int max){
    HDEVINFO set=SetupDiGetClassDevsW(&GUID_DEVINTERFACE_DISK,NULL,NULL,DIGCF_PRESENT|DIGCF_DEVICEINTERFACE);
    if(set==INVALID_HANDLE_VALUE)return -1;
    int n=0;
    SP_DEVICE_INTERFACE_DATA face={sizeof face};
    for(DWORD i=0;n<max && SetupDiEnumDeviceInterfaces(set,NULL,&GUID_DEVINTERFACE_DISK,i,&face);i++){
        __declspec(align(8)) BYTE raw[sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W)+600];
        SP_DEVICE_INTERFACE_DETAIL_DATA_W *d=(void *)raw;
        SP_DEVINFO_DATA dev={sizeof dev};
        d->cbSize=sizeof *d;
        struct disk_id *o=out+n;
        memset(o,0,sizeof *o);
        if(!SetupDiGetDeviceInterfaceDetailW(set,&face,d,sizeof raw,NULL,&dev) || wcslen(d->DevicePath)>=300)continue;
        wcscpy_s(o->path,300,d->DevicePath);
        if(!SetupDiGetDeviceInstanceIdW(set,&dev,o->instance,300,NULL))continue;
        DEVPROPTYPE type;
        FILETIME t={0};
        if(SetupDiGetDevicePropertyW(set,&dev,&DEVPKEY_Device_LastArrivalDate,&type,(BYTE *)&t,sizeof t,NULL,0))
            o->arrived=((UINT64)t.dwHighDateTime<<32)|t.dwLowDateTime;
        HANDLE h=CreateFileW(o->path,0,FILE_SHARE_READ|FILE_SHARE_WRITE,NULL,OPEN_EXISTING,0,NULL);
        if(h==INVALID_HANDLE_VALUE)continue;
        STORAGE_DEVICE_NUMBER id;
        DWORD got;
        BOOL ok=DeviceIoControl(h,IOCTL_STORAGE_GET_DEVICE_NUMBER,NULL,0,&id,sizeof id,&got,NULL);
        CloseHandle(h);
        if(!ok || id.DeviceType!=FILE_DEVICE_DISK)continue;
        o->number=id.DeviceNumber;
        n++;
    }
    SetupDiDestroyDeviceInfoList(set);
    return n;
}
// Disks that hold the Windows folder. They are never touched.
int system_disks(UINT32 *out,int max){
    WCHAR dir[MAX_PATH],volume[]=L"\\\\.\\C:";
    if(!GetSystemWindowsDirectoryW(dir,MAX_PATH))return -1;
    volume[4]=dir[0];
    HANDLE h=CreateFileW(volume,0,FILE_SHARE_READ|FILE_SHARE_WRITE,NULL,OPEN_EXISTING,0,NULL);
    if(h==INVALID_HANDLE_VALUE)return -1;
    __declspec(align(8)) BYTE raw[sizeof(VOLUME_DISK_EXTENTS)+16*sizeof(DISK_EXTENT)];
    VOLUME_DISK_EXTENTS *e=(void *)raw;
    DWORD got;
    BOOL ok=DeviceIoControl(h,IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,NULL,0,raw,sizeof raw,&got,NULL);
    CloseHandle(h);
    if(!ok || e->NumberOfDiskExtents>(DWORD)max)return -1;
    for(DWORD i=0;i<e->NumberOfDiskExtents;i++)out[i]=e->Extents[i].DiskNumber;
    return e->NumberOfDiskExtents;
}
// Letters of network drives of everyone signed in. They exist only in their sessions,
// so GetLogicalDrives does not show them to a service.
UINT32 mapped_letters(void){
    WCHAR user[256],path[300],name[8];
    UINT32 all=0;
    for(DWORD i=0;;i++){
        DWORD n=_countof(user);
        if(RegEnumKeyExW(HKEY_USERS,i,user,&n,NULL,NULL,NULL,NULL)!=ERROR_SUCCESS)break;
        HKEY k;
        swprintf_s(path,_countof(path),L"%ls\\Network",user);
        if(RegOpenKeyExW(HKEY_USERS,path,0,KEY_READ,&k)!=ERROR_SUCCESS)continue;
        for(DWORD j=0;;j++){
            n=_countof(name);
            LSTATUS rc=RegEnumKeyExW(k,j,name,&n,NULL,NULL,NULL,NULL);
            if(rc==ERROR_MORE_DATA)continue;
            if(rc!=ERROR_SUCCESS)break;
            WCHAR c=name[0]&~32;
            if(n==1 && c>=L'A' && c<=L'Z')all|=1u<<(c-L'A');
        }
        RegCloseKey(k);
    }
    return all;
}
HANDLE open_disk(const WCHAR *path,UINT32 number,int write){
    // A writer denies other writers and never falls back to a shared one.
    HANDLE h=CreateFileW(path,write?GENERIC_READ|GENERIC_WRITE:GENERIC_READ,
        write?FILE_SHARE_READ:FILE_SHARE_READ|FILE_SHARE_WRITE,NULL,OPEN_EXISTING,write?FILE_FLAG_WRITE_THROUGH:0,NULL);
    if(h==INVALID_HANDLE_VALUE)return NULL;
    STORAGE_DEVICE_NUMBER id;
    DWORD got;
    if(DeviceIoControl(h,IOCTL_STORAGE_GET_DEVICE_NUMBER,NULL,0,&id,sizeof id,&got,NULL)
       && id.DeviceNumber==number && id.DeviceType==FILE_DEVICE_DISK)return h;
    CloseHandle(h);
    SetLastError(ERROR_DEVICE_REINITIALIZATION_NEEDED);
    return NULL;
}
DEFINE_GUID(PART_HFS,0x48465300,0,0x11AA,0xAA,0x11,0,0x30,0x65,0x43,0xEC,0xAC);
DEFINE_GUID(PART_APFS,0x7C3457EF,0,0x11AA,0xAA,0x11,0,0x30,0x65,0x43,0xEC,0xAC);
DEFINE_GUID(PART_CORE,0x53746F72,0x6167,0x11AA,0xAA,0x11,0,0x30,0x65,0x43,0xEC,0xAC);
int disk_shape(HANDLE h,struct disk_shape *out){
    static __declspec(align(8)) BYTE raw[sizeof(DRIVE_LAYOUT_INFORMATION_EX)+128*sizeof(PARTITION_INFORMATION_EX)];
    DRIVE_LAYOUT_INFORMATION_EX *l=(void *)raw;
    DISK_GEOMETRY g;
    GET_LENGTH_INFORMATION len;
    DWORD got;
    memset(out,0,sizeof *out);
    if(!DeviceIoControl(h,IOCTL_DISK_GET_DRIVE_GEOMETRY,NULL,0,&g,sizeof g,&got,NULL) ||
       !DeviceIoControl(h,IOCTL_DISK_GET_LENGTH_INFO,NULL,0,&len,sizeof len,&got,NULL) ||
       !DeviceIoControl(h,IOCTL_DISK_GET_DRIVE_LAYOUT_EX,NULL,0,raw,sizeof raw,&got,NULL))return 0;
    out->size=len.Length.QuadPart;
    out->sector=g.BytesPerSector;
    for(DWORD i=0;i<l->PartitionCount && out->count<64;i++){
        PARTITION_INFORMATION_EX *p=l->PartitionEntry+i;
        UINT32 kind=0;
        if(p->PartitionStyle==PARTITION_STYLE_MBR)kind=p->Mbr.PartitionType==0xaf?1:0;
        else if(p->PartitionStyle==PARTITION_STYLE_GPT){
            if(IsEqualGUID(&p->Gpt.PartitionType,&PART_HFS))kind=1;
            else if(IsEqualGUID(&p->Gpt.PartitionType,&PART_APFS))kind=2;
            else if(IsEqualGUID(&p->Gpt.PartitionType,&PART_CORE))kind=3;
        }
        if(!kind || !p->PartitionLength.QuadPart)continue;
        struct disk_part *o=out->part+out->count++;
        o->start=p->StartingOffset.QuadPart;
        o->size=p->PartitionLength.QuadPart;
        o->kind=kind;
    }
    return 1;
}
// Climb from the disk to the device that is unplugged as one piece. A parent is
// taken only while the disk is its single child.
UINT32 eject_disk(WCHAR *instance){
    DEVINST node,best;
    ULONG status,problem,cap,size;
    if(CM_Locate_DevNodeW(&node,instance,CM_LOCATE_DEVNODE_NORMAL)!=CR_SUCCESS)return 1000;
    best=node;
    for(int i=0;i<4;i++){
        DEVINST parent,child,other;
        WCHAR id[MAX_DEVICE_ID_LEN];
        if(CM_Get_Parent(&parent,node,0)!=CR_SUCCESS || CM_Get_Child(&child,parent,0)!=CR_SUCCESS
           || child!=node || CM_Get_Sibling(&other,child,0)==CR_SUCCESS
           || CM_Get_Device_IDW(parent,id,MAX_DEVICE_ID_LEN,0)!=CR_SUCCESS
           || !_wcsnicmp(id,L"USB\\ROOT_HUB",12) || _wcsnicmp(id,L"USB\\",4))break;
        node=parent;
        size=sizeof cap;
        if(CM_Get_DevNode_Registry_PropertyW(node,CM_DRP_CAPABILITIES,NULL,&cap,&size,0)==CR_SUCCESS && cap&CM_DEVCAP_REMOVABLE)best=node;
    }
    if(CM_Get_DevNode_Status(&status,&problem,best,0)!=CR_SUCCESS || !(status&DN_REMOVABLE))return 1001;
    PNP_VETO_TYPE veto=PNP_VetoTypeUnknown;
    WCHAR name[MAX_PATH]=L"";
    CONFIGRET rc=CR_FAILURE;
    // Another program may hold the device for a moment right after the unmount.
    for(int i=0;i<4 && rc!=CR_SUCCESS;i++){
        if(i)Sleep(500);
        rc=CM_Request_Device_EjectW(best,&veto,name,MAX_PATH,0);
    }
    return rc==CR_SUCCESS?0:rc;
}

// One line in, one answer out. Four clients at a time.
typedef int (*answer_fn)(const char *,int,int admin,char *,int);
struct pipe_setup{const WCHAR *name;answer_fn answer;int trusted;};
static struct pipe_setup pipe_setup;
static HANDLE pipe_open(int first){
    // Signed-in users may talk to the pipe but not create further instances of it.
    SECURITY_ATTRIBUTES a={sizeof a};
    const WCHAR *text=pipe_setup.trusted?NULL:L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;IU)";
    if(text && !ConvertStringSecurityDescriptorToSecurityDescriptorW(text,SDDL_REVISION_1,&a.lpSecurityDescriptor,NULL))return INVALID_HANDLE_VALUE;
    HANDLE h=CreateNamedPipeW(pipe_setup.name,PIPE_ACCESS_DUPLEX|(first?FILE_FLAG_FIRST_PIPE_INSTANCE:0),
        PIPE_TYPE_BYTE|PIPE_READMODE_BYTE|PIPE_WAIT|PIPE_REJECT_REMOTE_CLIENTS,4,65536,4096,0,text?&a:NULL);
    if(a.lpSecurityDescriptor)LocalFree(a.lpSecurityDescriptor);
    return h;
}
static int is_admin(HANDLE pipe){
    BYTE sid[SECURITY_MAX_SID_SIZE];
    DWORD size=sizeof sid;
    BOOL member=FALSE;
    if(!CreateWellKnownSid(WinBuiltinAdministratorsSid,NULL,sid,&size) || !ImpersonateNamedPipeClient(pipe))return 0;
    if(!CheckTokenMembership(NULL,sid,&member))member=FALSE;
    if(!RevertToSelf())ExitProcess(3);
    return member;
}
static DWORD WINAPI pipe_loop(void *arg){
    HANDLE pipe=arg;
    char in[1024],*out=malloc(65536);
    if(!out)return 1;
    for(;;){
        if(ConnectNamedPipe(pipe,NULL) || GetLastError()==ERROR_PIPE_CONNECTED){
            int n=0;
            DWORD got;
            while(n<(int)sizeof in && ReadFile(pipe,in+n,sizeof in-n,&got,NULL) && got){
                n+=got;
                if(in[n-1]=='\n')break;
            }
            if(n && in[n-1]=='\n'){
                int size=pipe_setup.answer(in,n-1,pipe_setup.trusted||is_admin(pipe),out,65536);
                if(size>0 && WriteFile(pipe,out,size,&got,NULL))FlushFileBuffers(pipe);
            }
            DisconnectNamedPipe(pipe);
        }else Sleep(200);
    }
}
int pipe_start(const WCHAR *name,answer_fn answer,int trusted){
    pipe_setup.name=_wcsdup(name);
    pipe_setup.answer=answer;
    pipe_setup.trusted=trusted;
    for(int i=0;i<4;i++){
        HANDLE h=pipe_open(!i);
        if(h==INVALID_HANDLE_VALUE)return 0;
        HANDLE t=CreateThread(NULL,0,pipe_loop,h,0,NULL);
        if(!t)return 0;
        CloseHandle(t);
    }
    return 1;
}
HANDLE new_event(const WCHAR *name){
    HANDLE h=CreateEventW(NULL,FALSE,FALSE,name);
    if(h && GetLastError()==ERROR_ALREADY_EXISTS){
        CloseHandle(h);
        return NULL;
    }
    return h;
}

// ---- service control
#define SERVICE L"HFSBridge"
static SERVICE_STATUS_HANDLE status_handle;
static SERVICE_STATUS status;
static void (*service_body)(void);
static void (*service_end)(void);
static void (*service_power)(int);
static void report(DWORD state,DWORD wait){
    status.dwServiceType=SERVICE_WIN32_OWN_PROCESS;
    status.dwCurrentState=state;
    status.dwControlsAccepted=state==SERVICE_RUNNING?SERVICE_ACCEPT_STOP|SERVICE_ACCEPT_PRESHUTDOWN|SERVICE_ACCEPT_POWEREVENT:0;
    status.dwWaitHint=wait;
    status.dwCheckPoint=wait?status.dwCheckPoint+1:0;
    SetServiceStatus(status_handle,&status);
}
void service_waiting(void){if(status_handle)report(SERVICE_STOP_PENDING,10000);}
static DWORD WINAPI control(DWORD code,DWORD type,void *data,void *ctx){
    if(code==SERVICE_CONTROL_STOP || code==SERVICE_CONTROL_PRESHUTDOWN){
        report(SERVICE_STOP_PENDING,10000);
        service_end();
        return NO_ERROR;
    }
    if(code==SERVICE_CONTROL_POWEREVENT){
        // Windows waits a little while this runs. Shutting down with "fast startup"
        // comes here as well, not to PRESHUTDOWN.
        if(type==PBT_APMSUSPEND)service_power(0);
        if(type==PBT_APMRESUMEAUTOMATIC)service_power(1);
        return NO_ERROR;
    }
    return code==SERVICE_CONTROL_INTERROGATE?NO_ERROR:ERROR_CALL_NOT_IMPLEMENTED;
}
static void WINAPI service_main(DWORD argc,WCHAR **argv){
    status_handle=RegisterServiceCtrlHandlerExW(SERVICE,control,NULL);
    if(!status_handle)return;
    report(SERVICE_RUNNING,0);
    service_body();
    report(SERVICE_STOPPED,0);
}
int service_run(void (*body)(void),void (*end)(void),void (*power)(int)){
    SERVICE_TABLE_ENTRYW table[]={{SERVICE,service_main},{NULL,NULL}};
    service_body=body;
    service_end=end;
    service_power=power;
    return StartServiceCtrlDispatcherW(table);
}
// 1: stop and wait, 2: stop and delete, 3: create and start. Returns a Windows error code.
UINT32 service_control(int action,const WCHAR *command){
    SC_HANDLE m=OpenSCManagerW(NULL,NULL,SC_MANAGER_ALL_ACCESS),s;
    DWORD rc=0;
    if(!m)return GetLastError();
    if(action==3){
        s=CreateServiceW(m,SERVICE,L"HFSBridge",SERVICE_ALL_ACCESS,SERVICE_WIN32_OWN_PROCESS,SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,command,NULL,NULL,NULL,NULL,NULL);
        if(!s){rc=GetLastError();CloseServiceHandle(m);return rc;}
        SERVICE_DESCRIPTIONW about={L"Shows Mac drives (HFS+) in Windows."};
        SERVICE_PRESHUTDOWN_INFO grace={60000};
        SC_ACTION retry[]={{SC_ACTION_RESTART,5000},{SC_ACTION_RESTART,30000},{SC_ACTION_NONE,0}};
        SERVICE_FAILURE_ACTIONSW fail={86400,NULL,NULL,3,retry};
        ChangeServiceConfig2W(s,SERVICE_CONFIG_DESCRIPTION,&about);
        ChangeServiceConfig2W(s,SERVICE_CONFIG_PRESHUTDOWN_INFO,&grace);
        ChangeServiceConfig2W(s,SERVICE_CONFIG_FAILURE_ACTIONS,&fail);
        if(!StartServiceW(s,0,NULL))rc=GetLastError();
    }else{
        s=OpenServiceW(m,SERVICE,SERVICE_ALL_ACCESS);
        if(!s){rc=GetLastError();CloseServiceHandle(m);return rc==ERROR_SERVICE_DOES_NOT_EXIST?0:rc;}
        SERVICE_STATUS st;
        ControlService(s,SERVICE_CONTROL_STOP,&st);
        rc=ERROR_SERVICE_REQUEST_TIMEOUT;
        for(int i=0;i<450;i++){
            if(QueryServiceStatus(s,&st) && st.dwCurrentState==SERVICE_STOPPED){rc=0;break;}
            Sleep(200);
        }
        if(!rc && action==2 && !DeleteService(s))rc=GetLastError();
    }
    CloseServiceHandle(s);
    CloseServiceHandle(m);
    return rc;
}
int is_elevated(void){
    HANDLE t;
    TOKEN_ELEVATION e={0};
    DWORD n;
    if(!OpenProcessToken(GetCurrentProcess(),TOKEN_QUERY,&t))return 0;
    BOOL ok=GetTokenInformation(t,TokenElevation,&e,sizeof e,&n);
    CloseHandle(t);
    return ok && e.TokenIsElevated;
}
