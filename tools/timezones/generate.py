#!/usr/bin/env python3
"""Writes crates/dovetail-common/src/timezones.bin from the time zone files of a Linux system.

    zic -b slim -d /tmp/zones /usr/share/zoneinfo/tzdata.zi
    python3 tools/timezones/generate.py /tmp/zones crates/dovetail-common/src/timezones.bin

The data is the IANA time zone database, which is in the public domain.

Format, numbers with the lowest byte first:
    u16 number of names, then for each, sorted by the name in lower case: u8 length, name, u32 start of the zone
    zone: u16 number of changes, u8 number of types, u8 length of the rule
          changes: i64 second since 1970 each, then u8 type each
          types: i32 seconds east of UTC, u8 summer time, u8 length of the abbreviation, abbreviation
          rule for the time after the last change, as in the variable TZ
"""
import os
import struct
import sys


def read(path):
    data = open(path, 'rb').read()
    if data[:4] != b'TZif':
        return None

    def header(at):
        return struct.unpack('>6I', data[at + 20:at + 44])

    isut, isstd, leap, times, types, chars = header(0)
    at = 44 + times * 5 + types * 6 + chars + leap * 8 + isstd + isut
    isut, isstd, leap, times, types, chars = header(at)
    at += 44
    changes = struct.unpack(f'>{times}q', data[at:at + times * 8])
    at += times * 8
    kinds = data[at:at + times]
    at += times
    infos = [struct.unpack('>iBB', data[at + i * 6:at + i * 6 + 6]) for i in range(types)]
    at += types * 6
    abbreviations = data[at:at + chars]
    at += chars + leap * 12 + isstd + isut
    rule = data[at:].strip(b'\n')
    out = struct.pack('<HBB', times, types, len(rule)) + struct.pack(f'<{times}q', *changes) + kinds
    for offset, summer, start in infos:
        name = abbreviations[start:abbreviations.index(b'\0', start)]
        out += struct.pack('<iBB', offset, summer, len(name)) + name
    return out + rule


def main(source, target):
    zones, names = {}, []
    blob = b''
    for folder, _, files in os.walk(source):
        for file in files:
            path = os.path.join(folder, file)
            name = os.path.relpath(path, source)
            zone = None if name.startswith(('right', 'posix')) else read(path)
            if zone is None:
                continue
            if zone not in zones:
                zones[zone] = len(blob)
                blob += zone
            names.append((name.lower(), name.encode(), zones[zone]))
    names.sort()
    head = sum(1 + len(name) + 4 for _, name, _ in names) + 2
    out = struct.pack('<H', len(names))
    for _, name, start in names:
        out += struct.pack('<B', len(name)) + name + struct.pack('<I', head + start)
    open(target, 'wb').write(out + blob)
    print(len(names), 'names,', len(zones), 'zones,', len(out + blob), 'bytes')


main(*sys.argv[1:])
