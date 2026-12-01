"""Prints the clock track of the quinn time server, through the UniFFI bindings.

python3 clock.py <url> <certificate hash> [objects]
with moq.py and libmoq_uniffi.so on the PYTHONPATH, see bindings/run-examples.sh
"""

import sys

import moq


def main():
    url, certificate_hash = sys.argv[1], sys.argv[2]
    count = int(sys.argv[3]) if len(sys.argv) > 3 else None
    track = moq.connect(url, certificate_hash, False).subscribe("clock--second")
    received = 0
    while count is None or received < count:
        obj = track.next_object()
        if obj is None:
            break
        print(obj.payload.decode())
        received += 1


if __name__ == "__main__":
    main()
