// Icon in the notification area, and the actions behind Explorer's menu.
// It has no rights of its own: everything goes through the service's pipe.
#include <windows.h>
#include <shellapi.h>
#include <commctrl.h>
#include <stdio.h>
#include <string.h>
#pragma comment(lib,"user32")
#pragma comment(lib,"shell32")
#pragma comment(lib,"gdi32")
#pragma comment(lib,"advapi32")

#define TITLE L"HFSBridge"
#define MAX_DRIVES 26
static int german;
#define T(en,de) (german?de:en)

struct drive{WCHAR letter;char state[12];int enabled;ULONGLONG size;WCHAR note[200];};
static struct drive drives[MAX_DRIVES],shown[MAX_DRIVES];
static int drive_count,shown_count,running=1,polls;
static CRITICAL_SECTION guard;
static HWND window;
static NOTIFYICONDATAW icon;
static UINT taskbar_created;
#define WM_ICON (WM_APP+1)
#define WM_CHANGED (WM_APP+2)

// Messages of the service are English. These are the ones people get to see.
static const WCHAR *translate(const WCHAR *s){
    static const WCHAR *const words[][2]={
        {L"Files on this drive are still open",L"Auf diesem Laufwerk sind noch Dateien geöffnet."},
        {L"Another program is using this drive",L"Ein anderes Programm benutzt dieses Laufwerk."},
        {L"Saving failed, the drive may be full",L"Speichern fehlgeschlagen. Vielleicht ist das Laufwerk voll."},
        {L"The drive is still being opened",L"Das Laufwerk wird noch geöffnet."},
        {L"Another command is still running",L"Ein anderer Vorgang läuft noch."},
        {L"This is not a Mac drive shown by HFSBridge",L"Das ist kein Mac-Laufwerk von HFSBridge."},
        {L"APFS is not supported",L"APFS wird nicht unterstützt."},
        {L"Encrypted and Fusion drives are not supported",L"Verschlüsselte und Fusion-Laufwerke werden nicht unterstützt."},
        {L"Case-sensitive HFS+ is not supported",L"HFS+ mit Groß-/Kleinschreibung wird nicht unterstützt."},
        {L"No readable HFS+ volume found",L"Kein lesbares HFS+ gefunden."},
        {L"Writing is not possible on this volume",L"Auf diesem Laufwerk ist Schreiben nicht möglich."},
        {L"Writing needs a drive with 512-byte sectors",L"Schreiben geht nur auf Laufwerken mit 512-Byte-Sektoren."},
        {L"The drive was not ejected on the Mac. Connect it there once and eject it",L"Das Laufwerk wurde am Mac nicht ausgeworfen. Bitte dort einmal anschließen und auswerfen."},
        {L"Writing needs a journal. Turn it on in Disk Utility on a Mac",L"Zum Schreiben braucht das Laufwerk ein Journal. Das lässt sich am Mac im Festplattendienstprogramm einschalten."},
        {L"Writing needs more free space on this PC",L"Zum Schreiben braucht dieser PC mehr freien Speicherplatz."},
        {L"Another program has written to this drive. Connect it to a Mac once and eject it there",L"Ein anderes Programm hat auf dieses Laufwerk geschrieben. Bitte einmal am Mac anschließen und dort auswerfen."},
        {L"This drive has never been opened on a Mac. Connect it there once",L"Dieses Laufwerk wurde noch nie an einem Mac geöffnet. Bitte dort einmal anschließen."},
        {L"The journal of this drive is damaged. Repair the drive on a Mac first",L"Das Journal des Laufwerks ist beschädigt. Bitte das Laufwerk zuerst an einem Mac reparieren (Festplattendienstprogramm)."},
        {L"Time Machine drives are not supported",L"Time-Machine-Laufwerke werden nicht unterstützt."},
        {L"No free drive letter",L"Kein Laufwerksbuchstabe mehr frei."},
        {L"The drive is not connected any more",L"Das Laufwerk ist nicht mehr verbunden."},
        {L"The drive does not answer",L"Das Laufwerk antwortet nicht."},
        {L"WinFsp is not installed",L"WinFsp ist nicht installiert."},
        {L"The service gave no answer",L"Der Dienst antwortet nicht."},
        {L"This drive has a structure that is not supported yet, or it is damaged",L"Dieses Laufwerk hat einen Aufbau, der noch nicht unterstützt wird, oder ist beschädigt."},
        {L"The file counts on this drive are wrong. Repair the drive on a Mac first",L"Das Laufwerk muss zuerst an einem Mac repariert werden (Festplattendienstprogramm)."},
    };
    if(german)for(int i=0;i<_countof(words);i++)if(!wcscmp(s,words[i][0]))return words[i][1];
    return s;
}
// Returns 1 on success. out holds the answer or the reason.
static int ask(const char *line,char *out,int max){
    HANDLE h;
    DWORD got;
    int n=0;
    strcpy_s(out,max,"The service gave no answer");
    for(int i=0;;i++){
        // Identification only: whoever owns the pipe cannot act in our name.
        h=CreateFileW(L"\\\\.\\pipe\\HFSBridge",GENERIC_READ|GENERIC_WRITE,0,NULL,OPEN_EXISTING,SECURITY_SQOS_PRESENT|SECURITY_IDENTIFICATION,NULL);
        if(h!=INVALID_HANDLE_VALUE)break;
        if(GetLastError()!=ERROR_PIPE_BUSY || i==50)return 0;
        Sleep(100);
    }
    char *all=malloc(65537);
    if(all && WriteFile(h,line,(DWORD)strlen(line),&got,NULL))
        while(n<65536 && ReadFile(h,all+n,65536-n,&got,NULL) && got)n+=got;
    CloseHandle(h);
    if(!all)return 0;
    all[n]=0;
    int ok=!strncmp(all,"ok\n",3);
    if(ok)strncpy_s(out,max,all+3,_TRUNCATE);
    else if(!strncmp(all,"error\t",6)){
        all[strcspn(all,"\n")]=0;
        strncpy_s(out,max,all+6,_TRUNCATE);
    }
    free(all);
    return ok;
}
// The last drive that was unplugged without ejecting, as the service reports it.
static WCHAR lost_letter;
static ULONGLONG lost_number;
static int parse(char *text,struct drive *out){
    int n=0;
    char *next;
    for(char *line=strtok_s(text,"\n",&next);line && n<MAX_DRIVES;line=strtok_s(NULL,"\n",&next)){
        char *field[5]={line};
        int k=1;
        for(char *p=line;*p && k<5;p++)if(*p=='\t'){*p=0;field[k++]=p+1;}
        if(k<5)continue;
        if(!strcmp(field[1],"lost")){
            lost_letter=field[0][0];
            lost_number=_strtoui64(field[3],NULL,10);
            continue;
        }
        struct drive *d=out+n++;
        memset(d,0,sizeof *d);
        d->letter=field[0][0];
        strncpy_s(d->state,sizeof d->state,field[1],_TRUNCATE);
        d->enabled=field[2][0]=='1';
        d->size=_strtoui64(field[3],NULL,10);
        MultiByteToWideChar(CP_UTF8,0,field[4],-1,d->note,_countof(d->note)-1);
    }
    return n;
}
static int fetch_drives(struct drive *out,int *count){
    static char text[65536];
    static CRITICAL_SECTION once;
    static LONG made;
    if(!InterlockedExchange(&made,1))InitializeCriticalSection(&once);
    EnterCriticalSection(&once);
    int ok=ask("list\n",text,sizeof text);
    *count=ok?parse(text,out):0;
    LeaveCriticalSection(&once);
    return ok;
}
static int mounted(const struct drive *d){return !strcmp(d->state,"read")||!strcmp(d->state,"write");}
static const struct drive *find(const struct drive *d,int n,WCHAR letter){
    for(int i=0;i<n;i++)if(d[i].letter==letter)return d+i;
    return NULL;
}
static void label(const struct drive *d,WCHAR *out,int max){
    WCHAR root[]=L"H:\\",name[64]=L"";
    root[0]=d->letter;
    if(!mounted(d) || !GetVolumeInformationW(root,name,64,NULL,NULL,NULL,NULL,0))name[0]=0;
    if(d->letter=='-')swprintf_s(out,max,L"%ls, %llu GB",T(L"Mac drive",L"Mac-Laufwerk"),d->size/1000000000);
    else swprintf_s(out,max,L"%ls (%lc:)",name[0]?name:T(L"Mac drive",L"Mac-Laufwerk"),d->letter);
}
static void balloon(const WCHAR *text,DWORD kind){
    if(!window)return;
    icon.uFlags=NIF_INFO;
    icon.dwInfoFlags=kind;
    wcscpy_s(icon.szInfoTitle,64,TITLE);
    wcsncpy_s(icon.szInfo,256,text,_TRUNCATE);
    Shell_NotifyIconW(NIM_MODIFY,&icon);
}
static void say(const WCHAR *text,UINT kind){
    if(window)balloon(text,kind==MB_ICONERROR?NIIF_ERROR:NIIF_INFO);
    else MessageBoxW(NULL,text,TITLE,MB_OK|kind|MB_SETFOREGROUND);
}

// ---- actions, each on its own thread or in a process of its own
static int elevate(const WCHAR *args,int wait){
    WCHAR self[MAX_PATH];
    GetModuleFileNameW(NULL,self,MAX_PATH);
    SHELLEXECUTEINFOW e={sizeof e};
    e.fMask=SEE_MASK_NOCLOSEPROCESS;
    e.lpVerb=L"runas";
    e.lpFile=self;
    e.lpParameters=args;
    e.nShow=SW_SHOWNORMAL;
    e.hwnd=window;
    if(!ShellExecuteExW(&e))return -1;
    DWORD code=0;
    if(wait && e.hProcess){
        WaitForSingleObject(e.hProcess,INFINITE);
        GetExitCodeProcess(e.hProcess,&code);
    }
    if(e.hProcess)CloseHandle(e.hProcess);
    return (int)code;
}
static int act(const char *verb,WCHAR letter){
    char line[64],answer[512];
    WCHAR why[512],text[700];
    sprintf_s(line,sizeof line,"%s %c\n",verb,(char)letter);
    int ok=ask(line,answer,sizeof answer);
    MultiByteToWideChar(CP_UTF8,0,answer,-1,why,512);
    if(!ok){
        swprintf_s(text,700,L"%lc: %ls",letter,translate(why));
        say(text,MB_ICONERROR);
        return 1;
    }
    if(!strcmp(verb,"eject")){
        swprintf_s(text,700,!wcsncmp(why,L"removed",7)?T(L"You can unplug drive %lc: now.",L"Laufwerk %lc: kann jetzt entfernt werden.")
            :T(L"Drive %lc: is saved and closed. Use \"Safely Remove Hardware\" before you unplug it.",L"Laufwerk %lc: ist gespeichert und geschlossen. Vor dem Abziehen \"Hardware sicher entfernen\" benutzen."),letter);
        say(text,MB_ICONINFORMATION);
        return 0;
    }
    // The switch goes on in the service. Wait for its result.
    for(int i=0;i<1200;i++){
        struct drive now[MAX_DRIVES];
        int n;
        Sleep(250);
        if(!fetch_drives(now,&n))continue;
        const struct drive *d=find(now,n,letter);
        if(!d)break;
        if(!strcmp(d->state,"opening"))continue;
        int write=!strcmp(d->state,"write");
        if(write==!strcmp(verb,"write")){
            swprintf_s(text,700,write?T(L"Drive %lc: can be written now. Always eject it before you unplug it.",L"Laufwerk %lc: ist jetzt beschreibbar. Vor dem Abziehen immer auswerfen.")
                :T(L"Drive %lc: is read-only now.",L"Laufwerk %lc: ist jetzt schreibgeschützt."),letter);
            say(text,MB_ICONINFORMATION);
            return 0;
        }
        swprintf_s(text,700,L"%lc: %ls\n%ls",letter,T(L"The drive stays read-only.",L"Das Laufwerk bleibt schreibgeschützt."),translate(d->note));
        say(text,MB_ICONERROR);
        return 1;
    }
    return 1;
}
static int confirm_write(WCHAR letter){
    WCHAR text[900];
    swprintf_s(text,900,T(
        L"Allow writing on Mac drive %lc:?\n\nThis program is new. Make sure you have a backup of everything on this drive.",
        L"Schreiben auf Mac-Laufwerk %lc: erlauben?\n\nDieses Programm ist neu. Alles auf diesem Laufwerk muss vorher gesichert sein."),letter);
    return MessageBoxW(window,text,TITLE,MB_OKCANCEL|MB_ICONWARNING|MB_DEFBUTTON2|MB_SETFOREGROUND)==IDOK;
}
struct job{char verb[12];WCHAR letter;};
static DWORD WINAPI work(void *arg){
    struct job j=*(struct job *)arg;
    free(arg);
    if(!strcmp(j.verb,"eject")){
        act(j.verb,j.letter);
        return 0;
    }
    if(!strcmp(j.verb,"write") && !confirm_write(j.letter))return 0;
    WCHAR args[64];
    swprintf_s(args,64,L"approved-%hs %lc",j.verb,j.letter);
    elevate(args,0);
    return 0;
}
static void start(const char *verb,WCHAR letter){
    struct job *j=malloc(sizeof *j);
    if(!j)return;
    strcpy_s(j->verb,sizeof j->verb,verb);
    j->letter=letter;
    HANDLE t=CreateThread(NULL,0,work,j,0,NULL);
    if(t)CloseHandle(t);
    else free(j);
}
static void show(WCHAR letter){
    WCHAR root[]=L"H:\\";
    root[0]=letter;
    ShellExecuteW(NULL,L"open",root,NULL,NULL,SW_SHOWNORMAL);
}

// ---- the icon
static DWORD WINAPI poll(void *arg){
    while(running){
        struct drive now[MAX_DRIVES];
        int n,ok=fetch_drives(now,&n);
        EnterCriticalSection(&guard);
        memcpy(drives,now,sizeof now);
        drive_count=ok?n:-1;
        LeaveCriticalSection(&guard);
        PostMessageW(window,WM_CHANGED,0,0);
        Sleep(2000);
    }
    return 0;
}
static void changed(void){
    struct drive now[MAX_DRIVES];
    int n,any=0;
    EnterCriticalSection(&guard);
    memcpy(now,drives,sizeof now);
    n=drive_count;
    LeaveCriticalSection(&guard);
    if(n>=0){
        WCHAR text[400];
        for(int i=0;i<n;i++){
            const struct drive *old=now[i].letter=='-'?NULL:find(shown,shown_count,now[i].letter);
            any+=mounted(now+i);
            if(polls && mounted(now+i) && !old)show(now[i].letter);
            if(polls && mounted(now+i) && old && !mounted(old) && strcmp(old->state,"off"))show(now[i].letter);
            // Also when a drive opens read-only although it should be writable.
            if(now[i].note[0] && strcmp(now[i].state,"write") && strcmp(now[i].state,"opening") && now[i].letter!='-' && (!old || wcscmp(old->note,now[i].note))){
                swprintf_s(text,400,L"%lc: %ls",now[i].letter,translate(now[i].note));
                balloon(text,NIIF_WARNING);
            }
        }
        static ULONGLONG told;
        if(lost_number!=told){
            told=lost_number;
            swprintf_s(text,400,T(L"Drive %lc: was unplugged without ejecting. The last changes may be missing. Plug it in here again before you use it on a Mac.",
                L"Laufwerk %lc: wurde ohne Auswerfen getrennt. Die letzten Änderungen können fehlen. Bitte hier noch einmal anschließen, bevor es an den Mac kommt."),lost_letter);
            balloon(text,NIIF_WARNING);
        }
        memcpy(shown,now,sizeof now);
        shown_count=n;
        polls++;
    }
    icon.uFlags=NIF_TIP;
    if(n<0)wcscpy_s(icon.szTip,128,T(L"HFSBridge: the service is not running",L"HFSBridge: Der Dienst läuft nicht"));
    else swprintf_s(icon.szTip,128,T(L"HFSBridge: %d Mac drives",L"HFSBridge: %d Mac-Laufwerke"),any);
    Shell_NotifyIconW(NIM_MODIFY,&icon);
}
static void about(void){
    WCHAR text[1200];
    swprintf_s(text,1200,L"HFSBridge %hs\n%ls\n\nWinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\nhttps://github.com/winfsp/winfsp\n\n%ls",VERSION,
        T(L"Mac drives (HFS+) in Windows. Apache License 2.0, without any warranty.",L"Mac-Laufwerke (HFS+) in Windows. Apache-Lizenz 2.0, ohne jede Gewährleistung."),
        T(L"HFS+ and Mac are names used by Apple Inc. This program is not made or approved by Apple.",L"HFS+ und Mac sind Bezeichnungen von Apple Inc. Dieses Programm stammt nicht von Apple und ist nicht von Apple geprüft."));
    MessageBoxW(window,text,TITLE,MB_OK|MB_ICONINFORMATION);
}
static void menu(void){
    HMENU m=CreatePopupMenu();
    WCHAR text[300],name[100];
    if(drive_count<0)AppendMenuW(m,MF_GRAYED,0,T(L"The service is not running",L"Der Dienst läuft nicht"));
    else if(!shown_count)AppendMenuW(m,MF_GRAYED,0,T(L"No Mac drive connected",L"Kein Mac-Laufwerk angeschlossen"));
    // Command: action in the high bits, letter in the low byte.
    for(int i=0;i<shown_count && drive_count>=0;i++){
        struct drive *d=shown+i;
        int l=d->letter,write=!strcmp(d->state,"write");
        label(d,name,100);
        if(!mounted(d)){
            int opening=!strcmp(d->state,"opening");
            swprintf_s(text,300,L"%ls: %ls",name,opening?T(L"opening ...",L"wird geöffnet ..."):d->note[0]?translate(d->note):T(L"closed",L"geschlossen"));
            AppendMenuW(m,MF_GRAYED,0,text);
            if(!opening && d->letter!='-')AppendMenuW(m,0,0x500|l,T(L"    Open again",L"    Wieder öffnen"));
        }else{
            swprintf_s(text,300,L"%ls: %ls",name,write?T(L"read and write",L"lesen und schreiben"):T(L"read-only",L"schreibgeschützt"));
            AppendMenuW(m,0,0x100|l,text);
            if(d->note[0] && !write){
                swprintf_s(text,300,L"    %ls",translate(d->note));
                AppendMenuW(m,MF_GRAYED,0,text);
            }
            AppendMenuW(m,0,(write?0x400:0x300)|l,write?T(L"    Make read-only ...",L"    Schreibschutz einschalten ..."):T(L"    Allow writing ...",L"    Schreiben erlauben ..."));
            AppendMenuW(m,0,0x200|l,T(L"    Eject",L"    Auswerfen"));
        }
        AppendMenuW(m,MF_SEPARATOR,0,NULL);
    }
    AppendMenuW(m,0,1,T(L"About HFSBridge",L"Über HFSBridge"));
    AppendMenuW(m,0,2,T(L"Hide this icon",L"Symbol ausblenden"));
    POINT p;
    GetCursorPos(&p);
    SetForegroundWindow(window);
    int id=TrackPopupMenu(m,TPM_RETURNCMD|TPM_RIGHTBUTTON,p.x,p.y,0,window,NULL);
    PostMessageW(window,WM_NULL,0,0);
    DestroyMenu(m);
    WCHAR l=(WCHAR)(id&0xff);
    switch(id>>8){
        case 0: if(id==1)about(); if(id==2)DestroyWindow(window); break;
        case 1: show(l); break;
        case 2: start("eject",l); break;
        case 3: start("write",l); break;
        case 4: start("readonly",l); break;
        case 5: {
            char line[16],answer[256];
            sprintf_s(line,sizeof line,"open %c\n",(char)l);
            ask(line,answer,sizeof answer);
        }
    }
}
static void add_icon(void){
    icon.uFlags=NIF_MESSAGE|NIF_ICON|NIF_TIP;
    icon.uCallbackMessage=WM_ICON;
    wcscpy_s(icon.szTip,128,TITLE);
    Shell_NotifyIconW(NIM_ADD,&icon);
}
static LRESULT CALLBACK proc(HWND h,UINT msg,WPARAM w,LPARAM l){
    if(msg==WM_ICON && (LOWORD(l)==WM_RBUTTONUP || LOWORD(l)==WM_LBUTTONUP)){menu();return 0;}
    if(msg==WM_CHANGED){changed();return 0;}
    if(msg==WM_DESTROY){
        running=0;
        Shell_NotifyIconW(NIM_DELETE,&icon);
        PostQuitMessage(0);
        return 0;
    }
    if(taskbar_created && msg==taskbar_created){add_icon();return 0;}
    return DefWindowProcW(h,msg,w,l);
}
static int tray(void){
    CreateMutexW(NULL,FALSE,L"Local\\HFSBridgeTrayIcon");
    if(GetLastError()==ERROR_ALREADY_EXISTS)return 0;
    WNDCLASSW c={0};
    c.lpfnWndProc=proc;
    c.hInstance=GetModuleHandleW(NULL);
    c.lpszClassName=L"HFSBridgeTray";
    RegisterClassW(&c);
    InitializeCriticalSection(&guard);
    taskbar_created=RegisterWindowMessageW(L"TaskbarCreated");
    window=CreateWindowW(c.lpszClassName,TITLE,0,0,0,0,0,NULL,NULL,c.hInstance,NULL);
    if(!window)return 1;
    SHSTOCKICONINFO stock={sizeof stock};
    icon.cbSize=sizeof icon;
    icon.hWnd=window;
    icon.uID=1;
    icon.hIcon=SHGetStockIconInfo(SIID_DRIVEREMOVE,SHGSI_ICON|SHGSI_SMALLICON,&stock)==S_OK?stock.hIcon:LoadIconW(NULL,IDI_APPLICATION);
    add_icon();
    CloseHandle(CreateThread(NULL,0,poll,NULL,0,NULL));
    MSG m;
    while(GetMessageW(&m,NULL,0,0)>0){
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
    return 0;
}
// Run hfsbridge.exe beside us and show what it said.
static int setup(const WCHAR *what){
    WCHAR self[MAX_PATH],line[MAX_PATH+40],text[1200];
    GetModuleFileNameW(NULL,self,MAX_PATH);
    *(wcsrchr(self,'\\')+1)=0;
    swprintf_s(line,_countof(line),L"\"%lshfsbridge.exe\" %ls",self,what);
    SECURITY_ATTRIBUTES a={sizeof a,NULL,TRUE};
    HANDLE in,out;
    if(!CreatePipe(&in,&out,&a,0))return 1;
    SetHandleInformation(in,HANDLE_FLAG_INHERIT,0);
    STARTUPINFOW si={sizeof si};
    PROCESS_INFORMATION p;
    si.dwFlags=STARTF_USESTDHANDLES;
    si.hStdOutput=si.hStdError=out;
    BOOL ok=CreateProcessW(NULL,line,NULL,NULL,TRUE,CREATE_NO_WINDOW,NULL,NULL,&si,&p);
    CloseHandle(out);
    char said[1000];
    DWORD n=0,got,code=1;
    if(ok){
        while(n<sizeof said-1 && ReadFile(in,said+n,sizeof said-1-n,&got,NULL) && got)n+=got;
        WaitForSingleObject(p.hProcess,INFINITE);
        GetExitCodeProcess(p.hProcess,&code);
        CloseHandle(p.hProcess);
        CloseHandle(p.hThread);
    }
    CloseHandle(in);
    said[n]=0;
    MultiByteToWideChar(CP_UTF8,0,n?said:"hfsbridge.exe could not be started",-1,text,1200);
    MessageBoxW(NULL,text,TITLE,MB_OK|MB_SETFOREGROUND|(code?MB_ICONERROR:MB_ICONINFORMATION));
    return code;
}
int tray_main(void){
    int n;
    WCHAR **v=CommandLineToArgvW(GetCommandLineW(),&n);
    german=PRIMARYLANGID(GetUserDefaultUILanguage())==LANG_GERMAN;
    if(n<2)return tray();
    WCHAR l=n>2?towupper(v[2][0]):0;
    if(!wcscmp(v[1],L"eject") && l>='H' && l<='Z')return act("eject",l);
    if(!wcscmp(v[1],L"approved-write") && l>='H' && l<='Z')return act("write",l);
    if(!wcscmp(v[1],L"approved-readonly") && l>='H' && l<='Z')return act("readonly",l);
    if(!wcscmp(v[1],L"install") || !wcscmp(v[1],L"uninstall")){
        WCHAR args[40];
        swprintf_s(args,40,L"approved-%ls",v[1]);
        int code=elevate(args,1);
        if(!code && !wcscmp(v[1],L"install")){
            // Started from here, the icon runs without administrator rights.
            WCHAR to[MAX_PATH];
            ExpandEnvironmentStringsW(L"%ProgramFiles%\\HFSBridge\\hfsbridge-tray.exe",to,MAX_PATH);
            ShellExecuteW(NULL,L"open",to,NULL,NULL,SW_SHOWNORMAL);
        }
        return code;
    }
    if(!wcscmp(v[1],L"approved-install"))return setup(L"install");
    if(!wcscmp(v[1],L"approved-uninstall"))return setup(L"uninstall");
    return 2;
}
