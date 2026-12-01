"""PE import-tábla: a közvetlen és a késleltetett (delay-load) DLL-függőségek listája."""
import struct
import sys


def imports(path):
    d = open(path, 'rb').read()
    pe = struct.unpack_from('<I', d, 0x3C)[0]
    assert d[pe:pe + 4] == b'PE\0\0'
    coff = pe + 4
    nsec = struct.unpack_from('<H', d, coff + 2)[0]
    optsz = struct.unpack_from('<H', d, coff + 16)[0]
    opt = coff + 20
    magic = struct.unpack_from('<H', d, opt)[0]
    dd = opt + (112 if magic == 0x20B else 96)
    secs = []
    for i in range(nsec):
        s = opt + optsz + i * 40
        va, vsz, raw, rawsz = struct.unpack_from('<IIII', d, s + 12)[0:1] + struct.unpack_from('<I', d, s + 8) + struct.unpack_from('<II', d, s + 20)
        secs.append((va, max(vsz, rawsz), raw))

    def off(rva):
        for va, sz, raw in secs:
            if va <= rva < va + sz:
                return rva - va + raw
        raise ValueError(hex(rva))

    def cstr(o):
        return d[o:d.index(b'\0', o)].decode()

    out = {}
    for idx, kind, size, name_at in ((1, 'import', 20, 12), (13, 'delay', 32, 4)):
        rva = struct.unpack_from('<I', d, dd + idx * 8)[0]
        if not rva:
            continue
        o = off(rva)
        while True:
            name = struct.unpack_from('<I', d, o + name_at)[0]
            if not name:
                break
            out.setdefault(kind, []).append(cstr(off(name)))
            o += size
    return out


# Csak ezek a rendszer-DLL-ek megengedettek az egyfájlos Windows-buildben (minden Windows 10+
# gépen ott vannak). A VCRUNTIME*/MSVCP*/api-ms-win-crt-* (Visual C++ / UCRT) tiltott.
FORBIDDEN = ('vcruntime', 'msvcp', 'api-ms-win-crt-', 'ucrtbase')


if __name__ == '__main__':
    sys.stdout.reconfigure(encoding='utf-8')
    path = sys.argv[1]
    bad = []
    for k, v in imports(path).items():
        print(f'{k}: {len(v)}')
        for n in sorted(v, key=str.lower):
            print('  ' + n)
            if n.lower().startswith(FORBIDDEN):
                bad.append(n)
    if bad:
        print('HIBA: nem statikus C runtime:', ', '.join(bad))
        sys.exit(1)
    print('OK: nincs VC++ / UCRT függőség')
