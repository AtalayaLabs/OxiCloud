#!/usr/bin/env python3
"""Regenerate `tests/fixtures/geoip-country-test.mmdb`.

A few-hundred-byte MaxMind-format database, written from scratch, so the
API suite can exercise IP→country resolution end to end instead of only
the feature-off path. See `tests/api/auth_session_ip_columns.hurl` for the
asserting scenario and `docs/plan/ip-geolocation.md` for the feature.

**Why ours rather than a vendor's test file.** The addresses are RFC 5737
and RFC 3330 documentation/test ranges, which appear in NO vendor's data.
That makes the expected country OURS: exact, and incapable of drifting
when DB-IP or MaxMind publish next month. A test against a real database
can only assert the SHAPE of an answer — `1.1.1.1` is `AU`, Google's v6
resolver is `CA` while its v4 is `US`, and any of those may change.

Contents, and why each network is here:

    8.8.8.0/24        US    satisfies the reader's own startup probe
    198.51.100.0/24   FR    the "country resolved" branch
    203.0.113.0/24    —     DELIBERATELY ABSENT: the "no entry" branch

The third is the subtle one. `203.0.113.9` is the address that scenario
roams to, so leaving it out of the fixture means the file's two existing
assertions pin BOTH branches of the enrichment pass — a country present
on `created_ip` and absent on `last_seen_ip` — without adding a request.

`8.8.8.0/24` is here because `IpGeoLocationService::open` refuses a
database that resolves none of its three probe addresses: readable but
useless is a case a parse check alone would pass. A fixture that skipped
it would make the server fail-fast and take the whole API suite with it.
So the fixture meets the same "it answers" contract a real database does.

Each record is the minimum our reader needs — `{"country":{"iso_code":…}}`
and nothing else. No `continent`, no `names`, no `location`. That is not
laziness: it is the provider-neutrality claim made executable, since the
reader uses `decode_path(["country","iso_code"])` rather than
deserialising a vendor's record model. A fixture carrying MaxMind's full
shape could hide a dependency on a field DB-IP omits.

Committed as a generator alongside the binary, so the expected values are
reviewable and the fixture is reproducible. Not wired into the build — the
fixture is checked in and stable. To regenerate, from the repo root:

    python3 scripts/helpers/make-geoip-fixture.py

Verify it with the reader's own opt-in test, which asserts exactly the
contract above (a probe address resolves; documentation ranges do not):

    GEOIP_TEST_DATABASE=tests/fixtures/geoip-country-test.mmdb \\
        cargo test --features dev --lib ip_geolocation

Format reference: https://maxmind.github.io/MaxMind-DB/ — layout is
[search tree][16 zero bytes][data section][marker][metadata].
"""

import struct
import sys
from pathlib import Path

# 32-bit records keep the writer trivial (one node = two big-endian u32s).
# The spec allows 24, 28 or 32; real databases use the smaller two to save
# space, which a 400-byte fixture has no reason to care about.
RECORD_SIZE = 32
IP_VERSION = 4

# A fixed epoch, so regenerating produces a byte-identical file and a
# rebuild never shows up as a diff. 2026-12-01, matching the DB-IP release
# the feature was developed against.
BUILD_EPOCH = 1796092673

NETWORKS = [
    ("8.8.8.0/24", "US"),
    ("198.51.100.0/24", "FR"),
]

MARKER = b"\xab\xcd\xefMaxMind.com"


# ── data section encoding ────────────────────────────────────────────────
# Control byte: top 3 bits are the type, low 5 the size. Type 0 means the
# type is extended and the NEXT byte holds (type - 7). Sizes above 28 spill
# into following bytes.


def ctrl(type_num: int, size: int) -> bytes:
    if size < 29:
        size_bits, spill = size, b""
    elif size < 285:
        size_bits, spill = 29, bytes([size - 29])
    elif size < 65821:
        size_bits, spill = 30, struct.pack(">H", size - 285)
    else:
        size_bits, spill = 31, struct.pack(">I", size - 65821)[1:]

    if type_num <= 7:
        head = bytes([(type_num << 5) | size_bits])
    else:
        head = bytes([size_bits, type_num - 7])
    return head + spill


def enc_str(value: str) -> bytes:
    raw = value.encode("utf-8")
    return ctrl(2, len(raw)) + raw


def enc_uint(value: int, type_num: int) -> bytes:
    # Minimal big-endian, and zero is encoded as a zero-length payload.
    if value == 0:
        return ctrl(type_num, 0)
    width = (value.bit_length() + 7) // 8
    return ctrl(type_num, width) + value.to_bytes(width, "big")


def enc_map(pairs: list[tuple[str, bytes]]) -> bytes:
    out = ctrl(7, len(pairs))
    for key, encoded_value in pairs:
        out += enc_str(key) + encoded_value
    return out


def enc_array(items: list[bytes]) -> bytes:
    out = ctrl(11, len(items))
    for item in items:
        out += item
    return out


# ── search tree ─────────────────────────────────────────────────────────
# A binary trie over the address bits. Internal nodes get an index; a leaf
# points into the data section; an absent branch points at `node_count`,
# which the spec defines as "no data here".


def parse_cidr(cidr: str) -> tuple[int, int]:
    net, bits = cidr.split("/")
    octets = [int(o) for o in net.split(".")]
    if len(octets) != 4 or any(o < 0 or o > 255 for o in octets):
        raise ValueError(f"not an IPv4 network: {cidr}")
    value = int.from_bytes(bytes(octets), "big")
    return value, int(bits)


def build() -> bytes:
    # One data record per distinct country, so two networks in the same
    # country share an offset — which is also what a real database does.
    data_section = bytearray()
    offset_of: dict[str, int] = {}
    for _, iso in NETWORKS:
        if iso in offset_of:
            continue
        offset_of[iso] = len(data_section)
        data_section += enc_map([("country", enc_map([("iso_code", enc_str(iso))]))])

    root: dict = {}
    for cidr, iso in NETWORKS:
        value, prefix_len = parse_cidr(cidr)
        node = root
        for depth in range(prefix_len):
            bit = (value >> (31 - depth)) & 1
            if depth == prefix_len - 1:
                node[bit] = ("data", offset_of[iso])
            else:
                node = node.setdefault(bit, {})
                if not isinstance(node, dict):
                    raise ValueError(f"{cidr} is inside an earlier network")

    # Index internal nodes breadth-first; the root must be index 0.
    order: list[dict] = [root]
    index_of = {id(root): 0}
    cursor = 0
    while cursor < len(order):
        for bit in (0, 1):
            child = order[cursor].get(bit)
            if isinstance(child, dict):
                index_of[id(child)] = len(order)
                order.append(child)
        cursor += 1
    node_count = len(order)

    tree = bytearray()
    for node in order:
        for bit in (0, 1):
            child = node.get(bit)
            if child is None:
                record = node_count
            elif isinstance(child, dict):
                record = index_of[id(child)]
            else:
                # The spec's formula, read backwards: a reader computes the
                # data offset as `record - node_count - 16`.
                record = node_count + 16 + child[1]
            tree += struct.pack(">I", record)

    metadata = enc_map(
        [
            ("node_count", enc_uint(node_count, 6)),
            ("record_size", enc_uint(RECORD_SIZE, 5)),
            ("ip_version", enc_uint(IP_VERSION, 5)),
            # Named for what it is. Our reader logs this and never branches
            # on it — gating on `database_type` would reject every MaxMind
            # file, which an early draft of the plan would have done.
            ("database_type", enc_str("OxiCloud-Test-Country")),
            ("languages", enc_array([enc_str("en")])),
            ("binary_format_major_version", enc_uint(2, 5)),
            ("binary_format_minor_version", enc_uint(0, 5)),
            ("build_epoch", enc_uint(BUILD_EPOCH, 9)),
            (
                "description",
                enc_map([("en", enc_str("OxiCloud test fixture — documentation ranges only"))]),
            ),
        ]
    )

    return bytes(tree) + b"\x00" * 16 + bytes(data_section) + MARKER + metadata


def main() -> int:
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("tests/fixtures/geoip-country-test.mmdb")
    blob = build()
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_bytes(blob)
    print(f"wrote {out} ({len(blob)} bytes)")
    for cidr, iso in NETWORKS:
        print(f"  {cidr:<18} {iso}")
    print("  203.0.113.0/24     — absent on purpose (the no-entry branch)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
