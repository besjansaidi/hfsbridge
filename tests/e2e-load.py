"""Create, change and delete many files through the real service, then list what the
Mac must find. python e2e-load.py <program> <image> <files> <bytes per file>"""
import hashlib, os, subprocess, sys, time
from pathlib import Path
program, image, count, size = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), int(sys.argv[3]), int(sys.argv[4])
PIPE = 'HFSBridgeLoad%d' % os.getpid()
def ask(*words):
    r = subprocess.run([program, 'ask', PIPE, *words], capture_output=True, text=True, encoding='utf-8')
    return r.returncode == 0, (r.stdout + r.stderr).strip('\n')
def wait(wanted):
    t = time.time()
    while time.time() - t < 60:
        ok, text = ask('list'); s = text.split('\t')
        if ok and len(s) > 1 and s[1] == wanted: return s[0], time.time() - t
        time.sleep(.1)
    raise SystemExit(f'Expected {wanted}, got {text}')
import shutil; shutil.rmtree(image.with_suffix('.data'), ignore_errors=True)
FOLDER = 'Load %d' % time.time()
service = subprocess.Popen([program, 'foreground', PIPE, image], stdin=subprocess.PIPE)
try:
    letter, t = wait('write'); print(f'{image.name}: writable in {t:.1f} s'); root = letter + ':\\' + FOLDER + '\\'
    t = time.time(); os.mkdir(root); want = {}; slowest = 0
    for i in range(count):
        a = time.time(); data = hashlib.sha256(str(i).encode()).digest() * (size // 32 + 1); data = data[:size]
        with open(root + f'item {i:05}.bin', 'wb') as f: f.write(data)
        slowest = max(slowest, time.time() - a); want[f'item {i:05}.bin'] = hashlib.sha256(data).hexdigest()
    print(f'{count} files written in {time.time()-t:.1f} s, slowest {slowest:.2f} s'); t = time.time()
    for i in range(0, count, 3): os.remove(root + f'item {i:05}.bin'); del want[f'item {i:05}.bin']
    for i in range(1, count, 3):
        os.rename(root + f'item {i:05}.bin', root + f'renamed {i:05}.bin'); want[f'renamed {i:05}.bin'] = want.pop(f'item {i:05}.bin')
    print(f'deleted and renamed in {time.time()-t:.1f} s'); t = time.time()
    if len(sys.argv) > 5:
        # A large copy, with the size announced before the data.
        big = image.with_suffix('.copy'); mb = int(sys.argv[5])
        with big.open('wb') as f:
            for _ in range(mb): f.write(os.urandom(1 << 20))
        t = time.time(); subprocess.run(['cmd', '/c', 'copy', '/y', str(big), root + 'large.bin'], check=True, stdout=subprocess.DEVNULL)
        print(f'{mb} MB copied at {mb/(time.time()-t):.0f} MB/s')
        want['large.bin'] = hashlib.sha256(big.read_bytes()).hexdigest(); big.unlink()
    # Changes right after busy copies must be saved within seconds, without any help.
    import threading
    def children():
        r = subprocess.run(['powershell', '-NoProfile', '-Command', f'(Get-CimInstance Win32_Process -Filter "ParentProcessId={service.pid} AND Name=\'hfsbridge.exe\'").ProcessId'], capture_output=True, text=True, errors='replace')
        return [int(x) for x in r.stdout.split()]
    victim = children()[0]; stop = time.time() + 12; block = os.urandom(1 << 20)
    def busy(n):
        while time.time() < stop:
            with open(root + f'busy {n}.bin', 'wb', buffering=0) as f:
                for _ in range(4): f.write(block)
            with open(root + f'busy {n}.bin', 'rb', buffering=0) as f:
                while f.read(1 << 20): pass
    team = [threading.Thread(target=busy, args=(n,)) for n in range(3)]; [t.start() for t in team]; [t.join() for t in team]
    with open(root + 'last.bin', 'wb') as f: f.write(block)
    os.rename(root + 'last.bin', root + 'last change.bin'); want['last change.bin'] = hashlib.sha256(block).hexdigest()
    time.sleep(5); subprocess.run(['taskkill', '/F', '/PID', str(victim)], check=True, stdout=subprocess.DEVNULL); time.sleep(1)
    letter, t = wait('write'); root = letter + ':\\' + FOLDER + '\\'
    assert hashlib.sha256(Path(root + 'last change.bin').read_bytes()).hexdigest() == want['last change.bin'], 'The last change was not saved in time'
    for n in range(3): os.remove(root + f'busy {n}.bin')
    print('saved within 5 s after busy copies')
    # End the process behind the drive while files are being written.
    ask('eject', letter); wait('off'); ask('open', letter); letter, t = wait('write'); root = letter + ':\\' + FOLDER + '\\'
    killed = 0
    for round in range(2):
        os.makedirs(root + 'crash', exist_ok=True)
        victim = children(); subprocess.Popen(['powershell', '-NoProfile', '-Command', f'Start-Sleep -Milliseconds {2400 + 700 * round}; Stop-Process -Force -Id {victim[0]}'])
        try:
            for i in range(100000):
                with open(root + f'crash\\{round}-{i}.txt', 'wb') as f: f.write(b'x' * 3000)
        except OSError: killed += 1
        time.sleep(1); letter, t = wait('write'); print(f'back {t + 1:.1f} s after a crash at file {i}'); root = letter + ':\\' + FOLDER + '\\'
    assert killed == 2
    for name, h in want.items(): assert hashlib.sha256(Path(root + name).read_bytes()).hexdigest() == h, name
    # On a large volume the crash can come before the first save.
    os.makedirs(root + 'crash', exist_ok=True)
    for name in os.listdir(root + 'crash'):
        assert Path(root + 'crash\\' + name).read_bytes() in (b'x' * 3000, b''), name
        os.remove(root + 'crash\\' + name)
    os.rmdir(root + 'crash'); t = time.time()
    ok, text = ask('eject', letter); assert ok, text; print(f'ejected in {time.time()-t:.1f} s')
    wait('off'); ask('open', letter); letter, t = wait('write'); root = letter + ':\\' + FOLDER + '\\'
    assert sorted(os.listdir(root)) == sorted(want)
    for name, h in want.items(): assert hashlib.sha256(Path(root + name).read_bytes()).hexdigest() == h, name
    ok, text = ask('eject', letter); assert ok, text
    with image.with_suffix('.expected').open('w', newline='\n') as f:
        for name, h in want.items(): f.write(f'{h}  mnt/{FOLDER}/{name}\n')
    print('PASSED')
finally:
    service.stdin.close(); print('service ended', service.wait(60))
