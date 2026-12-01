"""Publishes objects on the track the server subscribes to, through the UniFFI bindings.

python3 publish.py <url> <certificate hash> [objects]
against `quinn_time_server <addr> <track>`, see bindings/run-examples.sh
"""

import sys
import time

import moq


def main():
    url, certificate_hash = sys.argv[1], sys.argv[2]
    count = int(sys.argv[3]) if len(sys.argv) > 3 else 3
    session = moq.connect(url, certificate_hash, True)
    request = session.next_request()
    publication = request.accept()
    for i in range(count):
        publication.send_object(f"python {i}".encode())
        publication.end_group()
    publication.finish()
    print(f"published {count} objects on {request.track()}")
    # sent is not delivered yet
    time.sleep(0.5)


if __name__ == "__main__":
    main()
