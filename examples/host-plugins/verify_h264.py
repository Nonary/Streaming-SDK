"""Receive the example host's H.264 streams and check every decoded pixel."""
import argparse
from pathlib import Path
import socket
import subprocess
import tempfile


def receive(host, database):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(15)
        port = str(listener.getsockname()[1])
        with subprocess.Popen([host, "h264", database, port]) as sender:
            try:
                client, _ = listener.accept()
                with client:
                    client.settimeout(15)
                    encoded = b"".join(iter(lambda: client.recv(65536), b""))
                if sender.wait(timeout=15):
                    raise RuntimeError("host returned an error")
            finally:
                if sender.poll() is None:
                    sender.kill()
    return subprocess.check_output(
        ["ffmpeg", "-v", "error", "-f", "h264", "-i", "pipe:0",
         "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"], input=encoded, timeout=30
    )


def verified_streams(host, database):
    for gain in (0, 9, 21, 0):
        if gain:
            subprocess.run([host, "enable", database, str(gain)], check=True, timeout=15)
        actual = receive(host, database)
        expected = bytearray()
        for frame in range(24):
            for row in range(90):
                for block in range(20):
                    value = (block * 13 + row * 7 + frame * 3) % 256
                    expected.extend(bytes([min(255, value + gain)]) * 8 * 3)
        if actual != expected:
            raise RuntimeError(f"unexpected H.264 output for gain {gain}")
        yield gain, actual
        if gain == 21:
            subprocess.run([host, "disable", database], check=True, timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    with tempfile.TemporaryDirectory() as directory:
        for gain, _ in verified_streams(parser.parse_args().host.resolve(), Path(directory) / "plugins.db"):
            print(f"verified 24 lossless H.264 frames over TCP with gain {gain}")
