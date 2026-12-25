#!/usr/bin/env python3
"""WKA40 — ELF section-level reproducibility differ.

Usage: repro_diff.py <reference-dir> <candidate-dir> <bin> [<bin> ...]

For every binary that is not byte-identical this prints:

  * size and sha256 of both files;
  * the exact list of ELF sections whose contents differ (in section order),
    with each section's size — this is what turns "the binaries differ" into
    "the difference lives in .rodata / .note.gnu.build-id / .text";
  * the first differing byte offset inside the first differing section, with
    a hex/ASCII window from both files;
  * every embedded absolute path (``/home/...``, ``/tmp/...``, ...) found in
    each file, split into "shared" and "only in A" / "only in B" — absolute
    build paths baked into .rodata are the classic cause of a rebuild that
    differs only in the checkout directory.

Exit status: 0 when every binary matches, 1 otherwise.
"""

import hashlib
import os
import re
import struct
import sys

# Absolute-path-shaped ASCII runs, the usual reproducibility leak.
PATH_RE = re.compile(rb"/(?:home|root|tmp|mnt|Users|build|workspace|opt)/[\x20-\x7e]{4,}")


def read_sections(path):
    """Return (file_bytes, {section_name: section_bytes}) for an ELF64 file."""
    with open(path, "rb") as f:
        data = f.read()
    if data[:4] != b"\x7fELF" or len(data) < 64:
        return data, {}
    if data[4] != 2:  # EI_CLASS: 1 = ELF32, 2 = ELF64
        return data, {}
    e_shoff = struct.unpack_from("<Q", data, 0x28)[0]
    e_shentsize = struct.unpack_from("<H", data, 0x3A)[0]
    e_shnum = struct.unpack_from("<H", data, 0x3C)[0]
    e_shstrndx = struct.unpack_from("<H", data, 0x3E)[0]
    if not e_shoff or not e_shnum or e_shentsize < 64:
        return data, {}
    hdrs = []
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        if off + 64 > len(data):
            break
        (name_off, _typ, _flags, _addr, sh_off, sh_size) = struct.unpack_from(
            "<IIQQQQ", data, off
        )
        hdrs.append((name_off, sh_off, sh_size))
    if e_shstrndx >= len(hdrs):
        return data, {}
    strtab_off = hdrs[e_shstrndx][1]
    sections = {}
    for name_off, sh_off, sh_size in hdrs:
        end = data.index(b"\0", strtab_off + name_off)
        name = data[strtab_off + name_off : end].decode("ascii", "replace")
        # SHT_NOBITS (.bss, .tbss) has no file payload; sh_off may be past EOF.
        if sh_off + sh_size > len(data):
            sections[name] = b""
        else:
            sections[name] = data[sh_off : sh_off + sh_size]
    return data, sections


def embedded_paths(data):
    found = set()
    for m in PATH_RE.finditer(data):
        found.add(m.group(0).decode("ascii", "replace"))
    return found


def first_diff(a, b):
    n = min(len(a), len(b))
    for i in range(n):
        if a[i] != b[i]:
            return i
    return n if len(a) != len(b) else -1


def hexwin(blob, at, span=48):
    lo = max(0, at - span // 2)
    hi = min(len(blob), at + span)
    chunk = blob[lo:hi]
    hexpart = " ".join(f"{c:02x}" for c in chunk)
    asc = "".join(chr(c) if 32 <= c < 127 else "." for c in chunk)
    return f"    @0x{lo:x}: {hexpart}\n    {asc}"


def compare_bin(ref_dir, cand_dir, name):
    a_path = os.path.join(ref_dir, name)
    b_path = os.path.join(cand_dir, name)
    problems = []
    if not os.path.isfile(a_path):
        return [f"{name}: missing in reference dir {ref_dir}"]
    if not os.path.isfile(b_path):
        return [f"{name}: missing in candidate dir {cand_dir}"]

    a_bytes = open(a_path, "rb").read()
    b_bytes = open(b_path, "rb").read()
    ha = hashlib.sha256(a_bytes).hexdigest()
    hb = hashlib.sha256(b_bytes).hexdigest()
    if ha == hb:
        print(f"OK   {name}  sha256={ha}  size={len(a_bytes)}")
        return []

    print(f"DIFF {name}")
    print(f"     A sha256={ha} size={len(a_bytes)}")
    print(f"     B sha256={hb} size={len(b_bytes)}")

    _, sec_a = read_sections(a_path)
    _, sec_b = read_sections(b_path)
    differing = []
    for sec in sec_a:
        if sec not in sec_b:
            differing.append((sec, "missing in B", 0))
            continue
        if sec_a[sec] != sec_b[sec]:
            differing.append((sec, "content", len(sec_a[sec])))
    for sec in sec_b:
        if sec not in sec_a:
            differing.append((sec, "missing in A", 0))
    if differing:
        print("     differing sections:")
        for sec, why, size in differing:
            print(f"       {sec:<24} {why:<14} {size} B")
    else:
        print("     differing sections: none (difference is outside section data)")

    # First differing section, byte level.
    for sec, why, _size in differing:
        if why != "content":
            continue
        sa, sb = sec_a[sec], sec_b[sec]
        at = first_diff(sa, sb)
        print(f"     first differing byte in {sec} at section offset 0x{at:x}")
        print("     A:")
        print(hexwin(sa, at))
        print("     B:")
        print(hexwin(sb, at))
        break
    if not differing:
        at = first_diff(a_bytes, b_bytes)
        print(f"     first differing file byte at 0x{at:x}")
        print("     A:")
        print(hexwin(a_bytes, at))
        print("     B:")
        print(hexwin(b_bytes, at))

    pa = embedded_paths(a_bytes)
    pb = embedded_paths(b_bytes)
    only_a = sorted(pa - pb)
    only_b = sorted(pb - pa)
    print(f"     embedded absolute paths: A={len(pa)} B={len(pb)} shared={len(pa & pb)}")
    for label, items in (("only in A", only_a), ("only in B", only_b)):
        if items:
            print(f"     paths {label} ({len(items)}):")
            for p in items[:8]:
                print(f"       {p}")
            if len(items) > 8:
                print(f"       ... {len(items) - 8} more")

    problems.append(f"{name}: sha256 {ha[:16]} != {hb[:16]}")
    return problems


def main(argv):
    if len(argv) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    ref_dir, cand_dir, bins = argv[1], argv[2], argv[3:]
    problems = []
    for name in bins:
        problems.extend(compare_bin(ref_dir, cand_dir, name))
    if problems:
        print("\nREPRO FAIL: %d mismatching binary/binaries" % len(problems))
        for p in problems:
            print(f"  - {p}")
        return 1
    print("\nREPRO OK: all %d binaries byte-identical" % len(bins))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
