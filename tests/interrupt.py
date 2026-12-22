"""End the drive process in the middle of a save, again and again, and check the drive
after each recovery. The drive may lose everything on it. Needs administrator rights
for the installed service.
python interrupt.py <pipe> <service pid> <letter> <state.json> <data folder> <rounds>"""
import ctypes, os, subprocess, sys, time
from pathlib import Path
pipe, parent, letter, state, data, rounds = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4], Path(sys.argv[5]), int(sys.argv[6])
PROGRAM = os.environ.get('HFS_PROGRAM', r'C:\Program Files\HFSBridge\hfsbridge.exe')
PHYSICAL = Path(__file__).with_name('physical.py')
k = ctypes.WinDLL('kernel32', use_last_error=True); k.OpenProcess.restype = ctypes.c_void_p
k.TerminateProcess.argtypes = [ctypes.c_void_p, ctypes.c_uint]; k.CloseHandle.argtypes = [ctypes.c_void_p]
def ask(*words):
    r = subprocess.run([PROGRAM, 'ask', pipe, *words], capture_output=True, text=True, encoding='utf-8')
    return r.returncode == 0, (r.stdout + r.stderr).strip('\n')
def writable():
    for _ in range(600):
        for line in ask('list')[1].split('\n'):
            s = line.split('\t')
            if s[0] == letter and s[1] == 'write': return
        time.sleep(.1)
    sys.exit('The drive did not come back: ' + ask('list')[1])
def child():
    q = f"(Get-CimInstance Win32_Process -Filter \"ParentProcessId={parent} AND Name='hfsbridge.exe'\" | Where-Object {{$_.CommandLine -match ' serve write '}}).ProcessId"
    r = subprocess.run(['powershell', '-NoProfile', '-Command', q], capture_output=True, text=True)
    h = k.OpenProcess(1, False, int(r.stdout.split()[0]))
    if not h: raise ctypes.WinError(ctypes.get_last_error())
    return h
unfinished = 0
for n in range(rounds):
    writable(); victim = child()
    writer = subprocess.Popen([sys.executable, PHYSICAL, pipe, letter, state, 'pull', '60'], stdout=subprocess.DEVNULL)
    # Let some saves pass, then strike a different time after one has begun.
    time.sleep(4 + n % 3); strike = False
    while writer.poll() is None and not strike:
        strike = any(data.glob('volumes/*/pending.bin')) or any(data.glob('pending.bin'))
    if not strike: sys.exit('No save seen')
    log = data / 'service.log'; before = log.stat().st_size
    time.sleep((n * 7 % 11) / 1000)
    if not k.TerminateProcess(victim, 9): raise ctypes.WinError(ctypes.get_last_error())
    k.CloseHandle(victim); writer.wait(30)
    # The service first has to notice, or it still reports the old state.
    while log.stat().st_size == before: time.sleep(.05)
    writable()
    while not os.path.isdir(letter + ':\\'): time.sleep(.05)
    recovered = b'recover ended, ok true' in log.read_bytes()[before:]
    unfinished += recovered
    r = subprocess.run([sys.executable, PHYSICAL, pipe, letter, state, 'after'], capture_output=True, text=True)
    print(f'round {n + 1}: ' + ('repaired, ' if recovered else 'nothing to repair, ') + ' | '.join(r.stdout.strip().split('\n')[-3:]), flush=True)
    if r.returncode: sys.exit(r.stdout + r.stderr)
    # Three breakdowns in a row would close the drive. This starts the count again.
    ok, text = ask('write', letter)
    if not ok: sys.exit(text)
writable(); print(f'INTERRUPTIONS PASSED: {rounds}, repairs needed: {unfinished}')
