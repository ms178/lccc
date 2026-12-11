#!/usr/bin/env python3
"""Independently resolve every exported symbol through BOTH ELF hash tables.

A synthesised .hash/.gnu.hash can be structurally plausible and still be
unusable: glibc's ld.so walks the bucket/chain arrays itself, so the only
meaningful test is to perform that walk. This reimplements the lookups from
the ELF gABI (.hash) and glibc's dl-lookup.c (.gnu.hash) against the raw
bytes of the produced image.
"""
import struct
import subprocess
import sys


def sections(path):
    out = subprocess.run(["readelf", "-SW", path], capture_output=True, text=True).stdout
    secs = {}
    for line in out.splitlines():
        line = line.strip()
        if not line.startswith("["):
            continue
        body = line[line.index("]") + 1:].split()
        if len(body) < 5:
            continue
        name, _, addr, off, size = body[0], body[1], body[2], body[3], body[4]
        try:
            secs[name] = (int(addr, 16), int(off, 16), int(size, 16))
        except ValueError:
            continue
    return secs


def elf_hash(name):
    h = 0
    for c in name:
        h = (h << 4) + c
        g = h & 0xF0000000
        if g:
            h ^= g >> 24
        h &= ~g & 0xFFFFFFFF
    return h


def gnu_hash(name):
    h = 5381
    for c in name:
        h = (h * 33 + c) & 0xFFFFFFFF
    return h


def dynsym_entry_size(path):
    """`Elf32_Sym` is 16 bytes and `Elf64_Sym` 24; the class is in `e_ident`."""
    with open(path, "rb") as f:
        ident = f.read(5)
    return {1: 16, 2: 24}[ident[4]]


def dynsym_names(blob, dynstr, stride):
    """Yield (index, name) for every entry in .dynsym.

    `st_name` is a 32-bit offset at offset 0 in BOTH classes, so only the
    stride differs; assuming 24 read a 32-bit table at the wrong offsets and
    then walked past the string table (`ValueError: subsection not found`).
    """
    for i in range(len(blob) // stride):
        st_name = struct.unpack_from("<I", blob, i * stride)[0]
        if st_name >= len(dynstr):
            raise SystemExit(f".dynsym[{i}] st_name {st_name} is outside .dynstr ({len(dynstr)} bytes)")
        end = dynstr.index(b"\0", st_name)
        yield i, dynstr[st_name:end].decode()


def lookup_sysv(hash_blob, dynsym, dynstr, want, stride):
    nbucket, nchain = struct.unpack_from("<II", hash_blob, 0)
    buckets = struct.unpack_from(f"<{nbucket}I", hash_blob, 8)
    chains = struct.unpack_from(f"<{nchain}I", hash_blob, 8 + 4 * nbucket)
    idx = buckets[elf_hash(want.encode()) % nbucket]
    seen = 0
    while idx != 0:
        st_name = struct.unpack_from("<I", dynsym, idx * stride)[0]
        end = dynstr.index(b"\0", st_name)
        if dynstr[st_name:end].decode() == want:
            return idx
        if idx >= len(chains):
            return None
        idx = chains[idx]
        seen += 1
        if seen > nchain:
            return None  # cycle
    return None


def lookup_gnu(gh, dynsym, dynstr, want, stride):
    nbuckets, symoffset, bloom_size, bloom_shift = struct.unpack_from("<IIII", gh, 0)
    # The bloom words are `Elf64_Xword` on ELFCLASS64 and `Elf32_Word` on
    # ELFCLASS32 -- the section's own `sh_entsize`, which is the word width.
    # Reading an ELF32 table as `<Q` halves the word count, mixes two words per
    # probe (`word >> (h % 64)` on a counter that only has 32 bits), and turns
    # the bucket index above into garbage: a structurally correct table then
    # looks broken. `stride` identifies the class (16 = Elf32_Sym).
    word = "I" if stride == 16 else "Q"
    bits = 32 if stride == 16 else 64
    bloom = struct.unpack_from(f"<{bloom_size}{word}", gh, 16)
    bo = 16 + (bits // 8) * bloom_size
    buckets = struct.unpack_from(f"<{nbuckets}I", gh, bo)
    co = bo + 4 * nbuckets
    h = gnu_hash(want.encode())

    word = bloom[(h // bits) % bloom_size]
    if not (word >> (h % bits)) & 1:
        return None, "bloom rejected a present symbol"
    if not (word >> ((h >> bloom_shift) % bits)) & 1:
        return None, "bloom rejected a present symbol"

    idx = buckets[h % nbuckets]
    if idx == 0:
        return None, "empty bucket for a present symbol"
    while True:
        off = co + 4 * (idx - symoffset)
        if off + 4 > len(gh):
            return None, "chain ran past end of .gnu.hash"
        chain = struct.unpack_from("<I", gh, off)[0]
        if (chain & ~1) == (h & ~1):
            st_name = struct.unpack_from("<I", dynsym, idx * stride)[0]
            end = dynstr.index(b"\0", st_name)
            if dynstr[st_name:end].decode() == want:
                return idx, None
        if chain & 1:
            return None, "chain terminated without a match"
        idx += 1


def symidx(gh):
    """First `.dynsym` index the `.gnu.hash` covers (glibc's `symndx`)."""
    return struct.unpack_from("<I", gh, 4)[0]


def main(path):
    secs = sections(path)
    blob = open(path, "rb").read()

    def read(name):
        if name not in secs:
            return None
        _, off, size = secs[name]
        return blob[off:off + size]

    dynsym, dynstr = read(".dynsym"), read(".dynstr")
    if dynsym is None or dynstr is None:
        print(f"{path}: no .dynsym/.dynstr")
        return 1

    stride = dynsym_entry_size(path)
    names = [n for i, n in dynsym_names(dynsym, dynstr, stride) if i != 0 and n]
    print(f"{path}: {len(names)} dynamic symbols")

    rc = 0
    sysv = read(".hash")
    if sysv:
        for n in names:
            if lookup_sysv(sysv, dynsym, dynstr, n, stride) is None:
                print(f"  SYSV-HASH FAIL: {n} not findable")
                rc = 1
        if rc == 0:
            print("  .hash      : all symbols resolve")
    else:
        print("  .hash      : absent")

    gh = read(".gnu.hash")
    if gh:
        bad = 0
        # glibc's `dl-lookup.c` starts every walk at `symidx`, so an entry
        # below it is deliberately NOT hashed (the null symbol, and the
        # undefined imports a linker places first). Demanding that those
        # bloom-filter as hits reports a *correct* table as broken: GCC 16.2's
        # own `-shared` output fails that way. Only entries at or above
        # `symidx` are lookup keys, so only those are checked.
        first = symidx(gh)
        lookup_names = [n for i, n in dynsym_names(dynsym, dynstr, stride) if i >= first and n]
        for n in lookup_names:
            idx, err = lookup_gnu(gh, dynsym, dynstr, n, stride)
            if idx is None:
                print(f"  GNU-HASH FAIL: {n}: {err}")
                bad = rc = 1
        if not bad:
            print("  .gnu.hash  : all symbols resolve")
        # A symbol that is absent must NOT resolve.
        idx, _ = lookup_gnu(gh, dynsym, dynstr, "definitely_not_here_xyz", stride)
        if idx is not None:
            print("  GNU-HASH FAIL: absent symbol resolved")
            rc = 1
    else:
        print("  .gnu.hash  : absent")
    return rc


if __name__ == "__main__":
    sys.exit(max(main(p) for p in sys.argv[1:]))
