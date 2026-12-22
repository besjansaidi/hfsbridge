"""End-to-end test: serve a volume image through the real service and WinFsp, without
administrator rights. python e2e.py <program> <image> <checksums of the Mac>"""
import hashlib, os, re, shutil, subprocess, sys, time
from pathlib import Path
program, image, sums = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), sys.argv[3]
PIPE = 'HFSBridgeTest%d' % os.getpid()

def ask(*words):
    r = subprocess.run([program, 'ask', PIPE, *words], capture_output=True, text=True, encoding='utf-8')
    return r.returncode == 0, r.stdout + r.stderr
def state():
    ok, text = ask('list')
    return text.strip('\n').split('\t') if ok and text.strip() else None
def wait(*wanted):
    begun = time.time()
    while time.time() - begun < 20:
        s = state()
        if s and s[1] in wanted: return s
        time.sleep(.1)
    raise SystemExit(f'Expected {wanted}, got {s}')
def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()
def windows(path):
    # Mac names as they appear here. ':' is what the shell on a Mac shows for '/'.
    out = []
    for part in path.split('/'):
        part = part.replace(':', '\uf022').replace('?', '\uf025')
        out.append(re.sub(r'\.$', '\uf029', part))
    return '\\'.join(out)
def compare(root, skip=()):
    seen = 0
    for line in Path(sums).read_text(encoding='utf-8').splitlines():
        want, name = line.split('  mnt/', 1)
        path = '\\\\?\\' + root + windows(name)
        if name in skip or not os.path.exists(path):
            print('  not shown:', name) if name not in skip else None
            continue
        assert digest(path) == want, name
        seen += 1
    print('same contents:', seen)

service = subprocess.Popen([program, 'foreground', PIPE, image], stdin=subprocess.PIPE)
try:
    t = time.time(); s = wait('write'); print(f'writable by itself after {time.time()-t:.1f} s', s)
    print('read-only', ask('readonly', s[0])); s = wait('read')
    root = s[0] + ':\\'
    compare(root)
    try:
        open(root + 'no.txt', 'w'); raise SystemExit('Read-only volume took a file')
    except OSError: pass
    print('write', ask('write', s[0])); t = time.time()
    s = wait('write'); print(f'writable after {time.time()-t:.1f} s', s)
    root = s[0] + ':\\'
    compare(root)
    # Work as Windows programs do.
    source = Path(os.environ['TEMP']) / f'e2e-{os.getpid()}'
    (source / 'Sub folder').mkdir(parents=True)
    (source / 'big.bin').write_bytes(os.urandom(40 << 20))
    for i in range(300): (source / 'Sub folder' / f'file {i:03}.txt').write_text(f'text {i}\n' * i)
    (source / 'read only.txt').write_text('x'); subprocess.run(['attrib', '+R', '+H', source / 'read only.txt'], check=True)
    t = time.time()
    r = subprocess.run(['robocopy', source, root + 'From Windows', '/E', '/R:0', '/NFL', '/NDL', '/NJH', '/NJS', '/NP'], capture_output=True, text=True)
    assert r.returncode < 8, r.stdout
    print(f'copied in {time.time()-t:.1f} s')
    (root and os.replace)(root + 'Photos\\large.raw', root + 'Photos\\renamed.raw')
    with open(root + 'Documents\\report.txt', 'r+b') as f:
        f.seek(0, 2); f.write(b'appended by Windows\n')
    temp = root + 'Documents\\new.tmp'; Path(temp).write_bytes(b'swapped in\n')
    os.replace(temp, root + 'Documents\\fresh.txt')
    os.remove(root + 'Photos\\fork.bin'); os.remove(root + 'Photos\\tagged.jpg')
    for i in range(1, 1501): os.remove(root + f'Many files\\note {i}.txt')
    os.makedirs(root + 'New\\a\\b'); os.rename(root + 'New\\a', root + 'New\\ä'); os.rmdir(root + 'New\\ä\\b')
    try: os.remove(root + 'Documents\\locked.txt'); raise SystemExit('Locked file deleted')
    except OSError: pass
    print(f'work done after {time.time()-t:.1f} s')
    with open(root + 'Documents\\report.txt', 'rb') as f:
        ok, text = ask('eject', s[0]); assert not ok and 'open' in text, text
    wait('write')
    expected = {}
    for folder, _, files in os.walk(root):
        for name in files:
            p = os.path.join(folder, name); expected[os.path.relpath(p, root)] = digest('\\\\?\\' + p)
    for p in source.rglob('*'):
        if p.is_file(): assert expected['From Windows\\' + str(p.relative_to(source))] == digest(p), p
    print('files before eject:', len(expected))
    ok, text = ask('eject', s[0]); print('eject:', ok, text.strip()); assert ok
    wait('off'); print(ask('open', s[0])); s = wait('write'); root = s[0] + ':\\'
    count = sum(len(f) for _, _, f in os.walk(root)); assert count == len(expected), count
    for name, want in expected.items(): assert digest('\\\\?\\' + root + name) == want, name
    print('all the same after reopening')
    ok, text = ask('eject', s[0]); assert ok, text
    out = image.with_suffix('.expected')
    back = {chr(0xf022): ':', chr(0xf025): '?', chr(0xf029): '.', '\\': '/'}
    with out.open('w', encoding='utf-8', newline='\n') as f:
        for name, want in expected.items():
            for a, b in back.items(): name = name.replace(a, b)
            f.write(f'{want}  mnt/{name}\n')
    print('PASSED')
finally:
    service.stdin.close(); print('service ended', service.wait(60))
    if 'source' in globals():
        subprocess.run(['attrib', '-R', '-H', source / 'read only.txt']); shutil.rmtree(source, ignore_errors=True)
