"""Build the program and put it into dist/HFSBridge-<version>.zip."""
import os, re, subprocess, sys, zipfile
from pathlib import Path
root = Path(__file__).resolve().parent.parent
version = re.search(r'^version = "([^"]+)"', (root / 'Cargo.toml').read_text(), re.M).group(1)
home = Path.home()
cargo = Path(os.environ.get('CARGO_HOME', home / '.cargo'))
# Panic messages name source files. Keep the folders of whoever builds out of them.
flags = ['-C', 'target-feature=+crt-static', f'--remap-path-prefix={cargo}=cargo', f'--remap-path-prefix={root}=.']
target = root / 'target' / 'package'
subprocess.run([cargo / 'bin' / 'cargo', 'build', '--release', '--locked', '--target-dir', target], cwd=root, check=True,
               env={**os.environ, 'CARGO_ENCODED_RUSTFLAGS': '\x1f'.join(flags)})
programs = [target / 'release' / name for name in ('hfsbridge.exe', 'hfsbridge-tray.exe')]
for p in programs:
    data = p.read_bytes().lower()
    for text in {str(home), home.name}:
        for form in (text.lower().encode(), text.lower().encode('utf-16-le')):
            if len(text) > 3 and form in data: sys.exit(f'{p.name} contains {text}')
launcher = '@echo off\r\nstart "" "%~dp0hfsbridge-tray.exe" install\r\n'
(root / 'dist').mkdir(exist_ok=True)
out = root / 'dist' / f'HFSBridge-{version}.zip'
with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as z:
    for p in programs: z.write(p, f'HFSBridge/{p.name}')
    for name in ('LICENSE', 'NOTICES.txt', 'README.md'): z.write(root / name, f'HFSBridge/{name}')
    z.writestr('HFSBridge/Install.cmd', launcher)
print(out, out.stat().st_size)
