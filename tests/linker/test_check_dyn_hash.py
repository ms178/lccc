#!/usr/bin/env python3
"""Red-team checks for the `.gnu.hash` lookup oracle.

`check_dyn_hash.py` is the only thing standing between a structurally plausible
hash table and one glibc can actually walk, so the oracle itself is tested here.
The three defects pinned below were all live: each one made the oracle reject a
*correct* table (or crash before checking anything), which is worse than having
no oracle -- a green run proved nothing.

No compiler is needed: the fixtures are minimal ELF objects written by hand.
"""
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ORACLE = ROOT / "tests" / "linker" / "check_dyn_hash.py"

# Two names whose GNU hashes land in different buckets of a 2-bucket table,
# plus the symbol that must NOT be findable.
NAMES = ["alpha_fn", "beta_fn"]


def gnu_hash(name: bytes) -> int:
    h = 5381
    for c in name:
        h = (h * 33 + c) & 0xFFFFFFFF
    return h


def elf_hash(name: bytes) -> int:
    h = 0
    for c in name:
        h = (h << 4) + c
        g = h & 0xF0000000
        if g:
            h ^= g >> 24
        h &= ~g & 0xFFFFFFFF
    return h


def build(class_bits: int, buckets: int = 2, symoffset: int = 1):
    """Return (blob, {section: (file_offset, bytes)}) for a tiny shared object.

    Layout mirrors what a linker emits: a null dynsym, `symoffset - 1` local
    entries that `.gnu.hash` deliberately does not cover, then the exported
    names in bucket order.
    """
    is64 = class_bits == 64
    sym_size = 24 if is64 else 16
    bloom_word = 8 if is64 else 4
    bloom_fmt = "<Q" if is64 else "<I"

    hashes = [gnu_hash(n.encode()) for n in NAMES]
    order = sorted(range(len(NAMES)), key=lambda i: (hashes[i] % buckets, i))
    sorted_names = [NAMES[i] for i in order]
    sorted_hashes = [hashes[i] for i in order]

    # Unhashed prefix: dynsym[0] is null, dynsym[1..symoffset] are locals.
    prefix = [""] + [f"local_{i}" for i in range(1, symoffset)]
    dyn_names = prefix + sorted_names

    dynstr = bytearray(b"\0")
    name_off = {}
    for n in dyn_names:
        if n:
            name_off[n] = len(dynstr)
            dynstr += n.encode() + b"\0"

    bloom_size = 1  # smallest power of two that glibc accepts
    shift2 = 0
    bloom = 0
    for h in sorted_hashes:
        w = (h // class_bits) % bloom_size
        assert w == 0
        bloom |= 1 << (h % class_bits)
        bloom |= 1 << ((h >> shift2) % class_bits)

    bucket_array = [0] * buckets
    for i, h in enumerate(sorted_hashes):
        b = h % buckets
        if bucket_array[b] == 0:
            bucket_array[b] = symoffset + i

    chains = []
    for i, h in enumerate(sorted_hashes):
        last = i + 1 == len(sorted_hashes) or (
            sorted_hashes[i + 1] % buckets != h % buckets
        )
        chains.append((h & ~1) | (1 if last else 0))

    gnu_hash_blob = (
        struct.pack("<IIII", buckets, symoffset, bloom_size, shift2)
        + struct.pack(bloom_fmt, bloom)
        + struct.pack(f"<{buckets}I", *bucket_array)
        + struct.pack(f"<{len(chains)}I", *chains)
    )

    dynsym_blob = bytearray(sym_size)  # null entry
    for n in dyn_names[1:]:
        if is64:
            dynsym_blob += struct.pack("<IBBHQQ", name_off[n], 0x12, 0, 1, 0x1000, 0)
        else:
            dynsym_blob += struct.pack("<IIIBBH", name_off[n], 0x1000, 0, 0x12, 0, 1)

    sections = {".gnu.hash": gnu_hash_blob, ".dynsym": bytes(dynsym_blob),
                ".dynstr": bytes(dynstr)}
    # Pack the payloads back to back after the ELF header.
    offsets, cursor = {}, 64
    body = bytearray()
    for name, blob in sections.items():
        while (cursor + len(body)) % 8:
            body += b"\0"
        offsets[name] = cursor + len(body)
        body += blob
    # A real section-header table (plus .shstrtab): the oracle reads sections
    # with `readelf -SW`, so a fixture without one cannot be inspected at all.
    shstr = bytearray(b"\0")
    shname = {}
    for name in [".gnu.hash", ".dynsym", ".dynstr", ".shstrtab"]:
        shname[name] = len(shstr)
        shstr += name.encode() + b"\0"
    while (cursor + len(body)) % 8:
        body += b"\0"
    shstr_off = cursor + len(body)
    body += shstr

    while (cursor + len(body)) % 8:
        body += b"\0"
    shoff = cursor + len(body)

    shentsize = 64 if is64 else 40
    header = bytearray(64)
    ident = b"\x7fELF" + bytes([2 if is64 else 1, 1, 1]) + b"\0" * 9
    assert len(ident) == 16
    header[0:16] = ident
    shnum = 5  # null + 4
    if is64:
        struct.pack_into("<Q", header, 0x28, shoff)
        struct.pack_into("<H", header, 0x3A, shentsize)
        struct.pack_into("<H", header, 0x3C, shnum)
        struct.pack_into("<H", header, 0x3E, 4)  # .shstrtab
    else:
        struct.pack_into("<I", header, 0x20, shoff)
        struct.pack_into("<H", header, 0x2E, shentsize)
        struct.pack_into("<H", header, 0x30, shnum)
        struct.pack_into("<H", header, 0x32, 4)

    def shdr(name_off, sh_type, off, size, link=0):
        if is64:
            return struct.pack("<IIQQQQIIQQ", name_off, sh_type, 0, 0, off, size,
                               link, 0, 8, 0)
        return struct.pack("<IIIIIIIIII", name_off, sh_type, 0, 0, off, size,
                           link, 0, 4, 0)

    tail = bytearray()
    tail += shdr(0, 0, 0, 0)
    tail += shdr(shname[".gnu.hash"], 0x6FFFFFF6, offsets[".gnu.hash"],
                 len(sections[".gnu.hash"]), 2)
    tail += shdr(shname[".dynsym"], 11, offsets[".dynsym"],
                 len(sections[".dynsym"]), 3)
    tail += shdr(shname[".dynstr"], 3, offsets[".dynstr"], len(sections[".dynstr"]))
    tail += shdr(shname[".shstrtab"], 3, shstr_off, len(shstr))
    blob = bytes(header) + bytes(body) + bytes(tail)
    return blob, offsets


class DynHashOracleTests(unittest.TestCase):
    def run_oracle(self, blob):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "fixture.so"
            path.write_bytes(blob)
            return subprocess.run([sys.executable, str(ORACLE), str(path)],
                                  capture_output=True, text=True)

    def assert_accepts(self, blob, label):
        result = self.run_oracle(blob)
        self.assertEqual(result.returncode, 0,
                         f"{label}: a correct table must be accepted:\n{result.stdout}{result.stderr}")
        self.assertIn("all symbols resolve", result.stdout, label)

    def test_elf64_fixture_resolves(self):
        blob, _ = build(64, symoffset=3)
        self.assert_accepts(blob, "ELF64")

    def test_elf32_fixture_resolves(self):
        """`Elf32_Sym` is 16 bytes and its bloom words are 32 bits.

        The oracle assumed 24/64 unconditionally, so on an ELF32 object it read
        the wrong stride, ran past `.dynstr` and died with
        `ValueError: subsection not found` -- reporting nothing at all.
        """
        blob, _ = build(32, symoffset=3)
        self.assert_accepts(blob, "ELF32")

    def test_unhashed_prefix_is_not_a_lookup_key(self):
        """glibc starts every walk at `symidx`; entries below it are not hashed.

        Demanding that they bloom-filter as hits rejects a correct table -- GCC
        16.2's own `-shared` output fails exactly that way.
        """
        blob, _ = build(64, symoffset=4)  # three unhashed entries
        self.assert_accepts(blob, "unhashed prefix")

    def test_empty_bucket_for_a_present_symbol_is_a_failure(self):
        blob, offsets = build(64)
        corrupted = bytearray(blob)
        off = offsets[".gnu.hash"]
        nbuckets, _, bloom_size, _ = struct.unpack_from("<IIII", corrupted, off)
        # Zero the whole bucket array.
        for k in range(nbuckets):
            struct.pack_into("<I", corrupted, off + 16 + 8 * bloom_size + 4 * k, 0)
        result = self.run_oracle(bytes(corrupted))
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("GNU-HASH FAIL", result.stdout)

    def test_bloom_rejection_of_a_present_symbol_is_a_failure(self):
        blob, offsets = build(64)
        corrupted = bytearray(blob)
        struct.pack_into("<Q", corrupted, offsets[".gnu.hash"] + 16, 0)
        result = self.run_oracle(bytes(corrupted))
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("bloom rejected a present symbol", result.stdout)

    def test_truncated_chain_is_a_failure(self):
        blob, offsets = build(64)
        corrupted = bytearray(blob)
        off = offsets[".gnu.hash"]
        nbuckets, _, bloom_size, _ = struct.unpack_from("<IIII", corrupted, off)
        first_chain = off + 16 + 8 * bloom_size + 4 * nbuckets
        struct.pack_into("<I", corrupted, first_chain, 0x7FFFFFF0)
        result = self.run_oracle(bytes(corrupted))
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("GNU-HASH FAIL", result.stdout)


if __name__ == "__main__":
    unittest.main()
