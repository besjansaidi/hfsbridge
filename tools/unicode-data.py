"""Regenerate the Unicode 3.2 normalization data used by HFS+ (Python standard library)."""
import unicodedata as ud
from pathlib import Path
db=ud.ucd_3_2_0
data=[]
for cp in range(0x110000):
    c=chr(cp)
    if 0xac00<=cp<=0xd7a3 or 0x2000<=cp<=0x2fff or 0xf900<=cp<=0xfaff or 0x2f800<=cp<=0x2fa1f:
        continue
    dec=db.decomposition(c)
    if dec and not dec.startswith('<'):
        data.append("D %X %s"%(cp,dec))
    if db.combining(c):
        data.append("C %X %d"%(cp,db.combining(c)))
Path('vendor/hfs-ucd32.txt').write_bytes(('\n'.join(data)+'\n').encode())
