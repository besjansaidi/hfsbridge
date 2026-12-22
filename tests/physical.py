"""Tests on a real drive that may lose everything on it.
python physical.py <pipe> <letter> <state.json> load <scale MB>    large files, many files, changes
python physical.py <pipe> <letter> <state.json> pull <seconds>     writes until the cable is pulled
python physical.py <pipe> <letter> <state.json> after              what is there after the pull
python physical.py <pipe> <letter> <state.json> verify
python physical.py <pipe> <letter> <state.json> expected <file>    checksums for the Mac
Contents come from the file's name, so no copy is needed on this PC."""
import hashlib, json, os, random, subprocess, sys, time
from pathlib import Path
PIPE, LETTER, STATE, MODE = sys.argv[1], sys.argv[2], Path(sys.argv[3]), sys.argv[4]
PROGRAM = os.environ.get('HFS_PROGRAM', r'C:\Program Files\HFSBridge\hfsbridge.exe')
ROOT = LETTER + ':\\'
MB = 1 << 20
# For small images: smaller files, and fewer of them kept.
SHRINK = int(os.environ.get('HFS_SHRINK', 1)); KEEP = 60 if SHRINK == 1 else 12
state = json.loads(STATE.read_text('utf-8')) if STATE.exists() else {'files': {}, 'pull': []}
def save(): STATE.write_text(json.dumps(state, ensure_ascii=False, indent=1), 'utf-8')
def ask(*words):
    r = subprocess.run([PROGRAM, 'ask', PIPE, *words], capture_output=True, text=True, encoding='utf-8')
    return r.returncode == 0, (r.stdout + r.stderr).strip('\n')
def pieces(seed, size):
    base = random.Random(seed).randbytes(MB)
    for n in range((size + MB - 1) // MB):
        # Each piece names its file and place, so a misplaced one cannot pass.
        head = f'{seed}|{n}|'.encode().ljust(256, b'.')
        yield (head + base[256:])[:min(MB, size - n * MB)]
def write(name, size):
    h = hashlib.sha256()
    with open(ROOT + name, 'wb', buffering=0) as f:
        for p in pieces(name, size):
            view = memoryview(p)
            while view: view = view[f.write(view):]
            h.update(p)
    return h.hexdigest()
def digest(name):
    h = hashlib.sha256()
    with open(ROOT + name, 'rb', buffering=0) as f:
        while b := f.read(8 * MB): h.update(b)
    return h.hexdigest()
def beginning(name, seed, size):
    """How much of the file is there, or None if it holds anything else."""
    have = os.path.getsize(ROOT + name)
    if have > size: return None
    with open(ROOT + name, 'rb') as f:
        for p in pieces(seed, have if have else 0):
            pass
        f.seek(0); left = have
        for p in pieces(seed, size):
            if not left: break
            got = f.read(min(left, len(p)))
            if got != p[:len(got)] or not got: return None
            left -= len(got)
    return have
def verify():
    bad = []
    for name, want in state['files'].items():
        try: ok = digest(name) == want
        except OSError as e: ok = False; print('  ', e)
        if not ok: bad.append(name); print('   WRONG', name)
    print(f'{len(state["files"]) - len(bad)} of {len(state["files"])} files right', flush=True)
    return not bad

if MODE == 'load':
    scale = int(sys.argv[5]); top = 'Windows %d' % int(time.time()); os.mkdir(ROOT + top); F = state['files']
    for name, size in (('huge.bin', 6 * scale), ('large 1.bin', 2 * scale), ('large 2.bin', 2 * scale), ('large 3.bin', 2 * scale + 0.0)):
        n = f'{top}\\{name}'; size = int(size * MB) + 777; t = time.time(); F[n] = write(n, size); save()
        print(f'{name}: {size / MB / (time.time() - t):.0f} MB/s', flush=True)
    a, b = f'{top}\\large 1.bin', f'{top}\\copy.bin'; t = time.time()
    subprocess.run(['cmd', '/c', 'copy', '/y', ROOT + a, ROOT + b], check=True, stdout=subprocess.DEVNULL); F[b] = F[a]
    print(f'copied on the drive in {time.time() - t:.0f} s')
    os.remove(ROOT + f'{top}\\large 2.bin'); del F[f'{top}\\large 2.bin']
    os.mkdir(ROOT + top + '\\Many files'); t = time.time()
    for i in range(2000):
        n = f'{top}\\Many files\\File {i:04}.txt'; F[n] = write(n, (i * 37) % 9000)
    for i in range(0, 2000, 3):
        n = f'{top}\\Many files\\File {i:04}.txt'; os.remove(ROOT + n); del F[n]
    for i in range(1, 2000, 3):
        n = f'{top}\\Many files\\File {i:04}.txt'; m = n.replace('File ', 'New name '); os.rename(ROOT + n, ROOT + m); F[m] = F.pop(n)
    print(f'2000 small files written, a third deleted, a third renamed in {time.time() - t:.0f} s')
    # Into the space just freed.
    n = f'{top}\\large 4.bin'; F[n] = write(n, 3 * scale * MB); save()
    sys.exit(0 if verify() else 1)
if MODE == 'pull':
    top = 'Pull %d' % int(time.time()); os.mkdir(ROOT + top); begun = time.time(); i = 0
    this = {'folder': top, 'begun': begun, 'files': []}; state['pull'].append(this); save()
    print('WRITING', flush=True); r = random.Random(1); told = 0
    try:
        while time.time() - begun < int(sys.argv[5]):
            size = r.choice((3000, 70000, 900000, 20 * MB, 90 * MB)) // SHRINK; n = f'{top}\\{i:05}.bin'
            this['files'].append([n, size, 0]); write(n, size); this['files'][-1][2] = time.time(); i += 1
            if i > KEEP and i % 4 == 0:
                old = this['files'][i - KEEP]; os.remove(ROOT + old[0]); old.append('deleted')
            time.sleep(.05)
            if time.time() - told > 10: told = time.time(); save()
        print('Nobody pulled the cable')
    except OSError as e: print('stopped:', e)
    this['end'] = time.time(); save(); print(f'{i} files finished in {this["end"] - begun:.0f} s', flush=True)
if MODE == 'after':
    ok = verify(); this = state['pull'][-1]; whole = part = gone = wrong = 0; last = first_lost = None
    there = set(os.listdir(ROOT + this['folder'])) if os.path.isdir(ROOT + this['folder']) else set()
    for n, size, closed, *deleted in this['files']:
        if n.split('\\')[1] not in there:
            if not deleted: gone += 1; first_lost = first_lost or closed or this['end']
            continue
        there.discard(n.split('\\')[1])
        have = beginning(n, n, size)
        if have is None: wrong += 1; print('   WRONG CONTENTS', n)
        elif have == size: whole += 1; last = closed or last; state['files'][n] = digest(n)
        else: part += 1; first_lost = first_lost or closed or this['end']; print(f'   {n}: {have} of {size} bytes'); state['files'][n] = digest(n)
    print(f'complete {whole}, beginning only {part}, missing {gone}, wrong contents {wrong}, unknown {len(there)}')
    if first_lost: print(f'the oldest loss was finished {this["end"] - first_lost:.0f} s before the end')
    good = ok and not wrong and not there
    save(); print('AFTER THE PULL: ' + ('PASSED' if good else 'FAILED')); sys.exit(not good)
if MODE == 'verify':
    t = time.time(); ok = verify(); size = sum(os.path.getsize(ROOT + n) for n in state['files'])
    print(f'{size / MB:.0f} MB read and hashed at {size / MB / (time.time() - t):.0f} MB/s'); sys.exit(not ok)
if MODE == 'expected':
    with open(sys.argv[5], 'w', encoding='utf-8', newline='\n') as f:
        for n, h in state['files'].items(): f.write(f'{h}  mnt/' + n.replace('\\', '/') + '\n')
    print(len(state['files']), 'files')
