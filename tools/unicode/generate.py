#!/usr/bin/env python3
"""Writes crates/dovetail-common/src/unicode.bin from the tables of the Unicode Character Database.

    python3 tools/unicode/generate.py UnicodeData.txt DerivedNormalizationProps.txt crates/dovetail-common/src/unicode.bin

PostgreSQL 18 uses version 16.0.0, which is at https://www.unicode.org/Public/16.0.0/ucd/

Format, numbers with the lowest byte first:
    u32 number of ranges of assigned characters, then for each u32 first and u32 last
    u32 number of ranges of combining classes, then for each u32 first, u32 last and u32 class
    u32 number of decompositions, sorted by the character, then for each u32 character, u32 start of its text in
        the list that follows, with the highest bit set if it is only for compatibility and the next one if the
        parts are never put together again; one more entry holds the end
    u32 characters of the decompositions
    27 tables of u16 for the bytes from 0x80 of a character set, 0 if a byte has no meaning
"""
import struct
import sys

CHARSETS = ['latin-1', 'iso8859-2', 'iso8859-3', 'iso8859-4', 'iso8859-9', 'iso8859-10', 'iso8859-13', 'iso8859-14',
            'iso8859-15', 'iso8859-16', 'iso8859-5', 'iso8859-6', 'iso8859-7', 'iso8859-8', 'cp1250', 'cp1251', 'cp1252',
            'cp1253', 'cp1254', 'cp1255', 'cp1256', 'cp1257', 'cp1258', 'cp866', 'cp874', 'koi8-r', 'koi8-u']


def main():
    data, props, target = sys.argv[1:]
    assigned, classes, parts = [], [], []
    first = None
    for line in open(data, encoding='ascii'):
        fields = line.split(';')
        code, name = int(fields[0], 16), fields[1]
        if name.endswith(', First>'):
            first = code
            continue
        start = first if first is not None else code
        first = None
        if assigned and assigned[-1][1] == start - 1:
            assigned[-1][1] = code
        else:
            assigned.append([start, code])
        if fields[3] != '0':
            number = int(fields[3])
            if classes and classes[-1][1] == start - 1 and classes[-1][2] == number:
                classes[-1][1] = code
            else:
                classes.append([start, code, number])
        if fields[5]:
            words = fields[5].split()
            compatible = words[0].startswith('<')
            parts.append((code, compatible, [int(w, 16) for w in words[compatible:]]))
    excluded = set()
    for line in open(props, encoding='utf-8'):
        fields = [f.strip() for f in line.split('#')[0].split(';')]
        if len(fields) == 2 and fields[1] == 'Full_Composition_Exclusion':
            low, _, high = fields[0].partition('..')
            excluded.update(range(int(low, 16), int(high or low, 16) + 1))
    out = struct.pack('<I', len(assigned)) + b''.join(struct.pack('<2I', *r) for r in assigned)
    out += struct.pack('<I', len(classes)) + b''.join(struct.pack('<3I', *r) for r in classes)
    out += struct.pack('<I', len(parts))
    text = []
    for code, compatible, chars in parts:
        out += struct.pack('<2I', code, len(text) | compatible << 31 | (code in excluded) << 30)
        text += chars
    out += struct.pack('<2I', 0xFFFFFFFF, len(text)) + b''.join(struct.pack('<I', c) for c in text)
    for name in CHARSETS:
        for byte in range(0x80, 0x100):
            char = bytes([byte]).decode(name, 'replace')
            out += struct.pack('<H', 0 if char == '\ufffd' else ord(char))
    open(target, 'wb').write(out)
    print(len(assigned), 'ranges,', len(classes), 'classes,', len(parts), 'decompositions,', len(out), 'bytes')


main()
