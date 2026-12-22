"""Compare volumes, as the real service shows them, with the Mac's checksums."""
import hashlib, os, subprocess, sys, time
from pathlib import Path
program = Path(sys.argv[1]).resolve(); images = [Path(p).resolve() for p in sys.argv[2:]]; PIPE = 'HFSBridgeRead%d' % os.getpid()
import shutil; shutil.rmtree(images[0].with_suffix('.data'), ignore_errors=True)
def ask(*w):
    r = subprocess.run([program, 'ask', PIPE, *w], capture_output=True, text=True, encoding='utf-8'); return r.stdout + r.stderr
service = subprocess.Popen([program, 'foreground', PIPE, *images], stdin=subprocess.PIPE); failed = 0
try:
    t = time.time(); rows = []
    while time.time() - t < 30 and (len(rows) < len(images) or any(r[1] == 'opening' for r in rows)):
        time.sleep(.2); rows = [l.split('\t') for l in ask('list').splitlines() if '\t' in l]
    for image, row in zip(images, rows):
        print(image.name, row[1], row[4])
        if row[1] not in ('read', 'write'): print(image.name, row); failed = 1; continue
        want = {}
        for line in image.with_suffix('.sha').read_text(encoding='utf-8').splitlines():
            h, name = line.split('  mnt/', 1); want[name.replace('/', '\\')] = h
        root = row[0] + ':\\'; found = {}
        for folder, _, files in os.walk(root):
            for f in files: p = os.path.join(folder, f); found[os.path.relpath(p, root)] = hashlib.sha256(Path(p).read_bytes()).hexdigest()
        same = found == want; failed |= not same
        print(image.name, len(found), 'files,', 'same as on the Mac' if same else 'DIFFERENT %s' % sorted(set(want.items()) ^ set(found.items()))[:4])
        print('  write:', ask('write', row[0]).strip())
    time.sleep(3); print(ask('list'))
finally:
    service.stdin.close(); service.wait(60)
sys.exit(failed)
