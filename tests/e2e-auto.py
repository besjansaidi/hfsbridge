"""New volumes open for writing by themselves, and looking at them changes nothing.
python e2e-auto.py <program> <image>"""
import hashlib, os, shutil, subprocess, sys, time
from pathlib import Path
program, image = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(); data = image.with_suffix('.data')
PIPE = 'HFSBridgeAuto%d' % os.getpid(); shutil.rmtree(data, ignore_errors=True)
def digest():
    h = hashlib.sha256()
    with image.open('rb') as f:
        while b := f.read(1 << 24): h.update(b)
    return h.hexdigest()
def ask(*w):
    r = subprocess.run([program, 'ask', PIPE, *w], capture_output=True, text=True, encoding='utf-8'); return r.returncode == 0, (r.stdout + r.stderr).strip('\n')
def wait(wanted):
    begun = time.time()
    while time.time() - begun < 30:
        s = ask('list')[1].split('\t')
        if len(s) > 1 and s[1] == wanted: return s
        time.sleep(.05)
    raise SystemExit(f'Expected {wanted}, got {s}')
def takes(letter):
    try: open(letter + ':\\probe.txt', 'w').close(); os.remove(letter + ':\\probe.txt'); return True
    except OSError: return False
def serve(): return subprocess.Popen([program, 'foreground', PIPE, image], stdin=subprocess.PIPE)
def end(s): s.stdin.close(); s.wait(60)
slow = image.with_suffix('.gone'); slow.unlink(missing_ok=True); before = digest(); s = serve()
try:
    t = time.time(); l = wait('write')[0]; print(f'new volume writable after {time.time() - t:.1f} s')
    n = sum(len(f) for _, _, f in os.walk(l + ':\\')); print(n, 'files listed')
    for folder, _, files in os.walk(l + ':\\'):
        for f in files[:3]: open(os.path.join(folder, f), 'rb').read(5000)
    assert ask('eject', l)[0]; wait('off')
    assert not any(p.is_file() for p in (data / 'volumes').rglob('*')), 'First mount left files on the PC'
    assert digest() == before, 'Looking at the volume changed it'; print('unchanged after looking at it')
    ask('open', l); l = wait('write')[0]; assert takes(l)
    assert ask('readonly', l)[0]; l = wait('read')[0]; assert not takes(l)
finally: end(s)
s = serve()
try:
    l = wait('read')[0]; assert not takes(l); print('stays read-only after a restart')
    assert ask('write', l)[0]; l = wait('write')[0]; assert takes(l)
    # Gone after an eject is fine. Gone while open for writing has to be reported.
    away = image.with_suffix('.away')
    def vanish(wanted):
        os.replace(image, away); begun = time.time(); seen = False
        while time.time() - begun < 5: seen |= '\tlost\t' in ask('list')[1]; time.sleep(.1)
        os.replace(away, image); assert seen == wanted, f'reported as unplugged: {seen}'
    assert ask('eject', l)[0]; vanish(False)
    time.sleep(6); l = wait('write')[0]; assert takes(l); vanish(True); print('unplugging is told apart from ejecting')
    # Sleep saves at once. A drive that is gone afterwards is no reason to warn.
    time.sleep(7); l = wait('write')[0]; Path(l + ':\\before sleep.txt').write_text('saved')
    assert ask('sleep')[0]; log = image.with_suffix('.data') / 'service.log'
    line = [x for x in log.read_text('utf-8').splitlines() if 'Going to sleep' in x][-1]; print(line.split(' ', 1)[1]); assert ' 0 not finished' in line
    os.replace(image, away)
    assert ask('wake')[0]; begun = time.time(); seen = False
    while time.time() - begun < 7: seen |= '\tlost\t' in ask('list')[1]; time.sleep(.1)
    os.replace(away, image); assert not seen, 'Warned after sleep'
    l = wait('write')[0]; assert Path(l + ':\\before sleep.txt').read_text() == 'saved'; os.remove(l + ':\\before sleep.txt'); print('no warning after sleep')
    # The drive is listed after sleep but does not answer yet: wait for it, without a message.
    def touch():
        with image.open('r+b') as f:
            f.seek(1024 + 68); w = int.from_bytes(f.read(4), 'big') + 1; f.seek(1024 + 68); f.write(w.to_bytes(4, 'big'))
    for mode in ('write', 'read'):
        time.sleep(3); assert ask('readonly', l)[0] if mode == 'read' else True; l = wait(mode)[0]
        assert ask('sleep')[0]; touch(); slow.touch()
        assert ask('wake')[0]; begun = time.time(); states = set()
        while time.time() - begun < 9:
            if time.time() - begun > 7: slow.unlink(missing_ok=True)
            now = ask('list')[1].split('\t'); states.add(now[1]); assert not any(now[4:]), now; time.sleep(.05)
        assert 'off' not in states and 'opening' in states, states; l = wait(mode)[0]
    assert ask('write', l)[0]; l = wait('write')[0]; assert takes(l); print('waits quietly for a drive that comes back late')
    # A Mac has used the drive during sleep: the old state must not be written.
    def closed(): return sum(' ended, ok false' in x for x in log.read_text('utf-8').splitlines())
    for mode in ('write', 'read'):
        time.sleep(3); assert ask('readonly', l)[0] if mode == 'read' else True; l = wait(mode)[0]
        assert ask('sleep')[0]; n = closed()
        touch(); assert ask('wake')[0]; begun = time.time()
        while closed() == n and time.time() - begun < 10: time.sleep(.1)
        assert closed() == n + 1, 'The old state stayed open'; l = wait(mode)[0]
    assert ask('write', l)[0]; l = wait('write')[0]; assert takes(l); print('changes made elsewhere during sleep are noticed')
    assert ask('eject', l)[0]; wait('off')
finally: slow.unlink(missing_ok=True); end(s)
print('AUTO PASSED')
