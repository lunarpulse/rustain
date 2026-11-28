"""Export redacted trial session files without following task-owned links."""

import os
import re
import shutil
import stat
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def directory(name, parent=None):
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


@contextmanager
def regular(name, parent):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise ValueError("not a standalone regular file")
        with os.fdopen(fd, "rb", closefd=False) as handle:
            yield handle
    finally:
        os.close(fd)


def redact(data, keys):
    for value, replacement in keys:
        data = data.replace(value, replacement)
    return data


def write_file(name, destination, content):
    fd = os.open(
        name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
        mode=0o600, dir_fd=destination,
    )
    with os.fdopen(fd, "wb") as output:
        output.write(content)


def copy_files(source, destination, keys, mount):
    failed = False
    for name in sorted(os.listdir(source)):
        if name.startswith("."):
            continue
        encoded = os.fsencode(name)
        if redact(encoded, keys) != encoded:
            failed = True
            continue
        try:
            info = os.stat(name, dir_fd=source, follow_symlinks=False)
            if stat.S_ISDIR(info.st_mode):
                with directory(name, source) as child:
                    if os.fstat(child).st_dev != mount:
                        failed = True
                        continue
                    os.mkdir(name, mode=0o700, dir_fd=destination)
                    with directory(name, destination) as output:
                        failed |= copy_files(child, output, keys, mount)
            elif stat.S_ISREG(info.st_mode):
                with regular(name, source) as handle:
                    if os.fstat(handle.fileno()).st_dev != mount:
                        failed = True
                        continue
                    content = redact(handle.read(), keys)
                write_file(name, destination, content)
            else:
                failed = True
        except (OSError, ValueError):
            failed = True
    return failed


def collect(data_root, destination, keys):
    failed = False
    with directory(data_root) as root:
        mount = os.fstat(root).st_dev
        try:
            with directory("session-stores", root) as stores, directory("v1", stores) as current:
                if any(os.fstat(fd).st_dev != mount for fd in (stores, current)):
                    return True
                for key in sorted(os.listdir(current)):
                    if key.startswith("."):
                        continue
                    if not re.fullmatch(r"[a-f0-9]{64}", key):
                        failed = True
                        continue
                    try:
                        with directory(key, current) as bucket, directory("sessions", bucket) as sessions:
                            if any(os.fstat(fd).st_dev != mount for fd in (bucket, sessions)):
                                failed = True
                                continue
                            failed |= copy_files(sessions, destination, keys, mount)
                    except (OSError, ValueError):
                        failed = True
        except FileNotFoundError:
            pass  # No external store was activated by this turn.
    return failed


def publish_logs(data_root, logs, keys):
    failed = False
    diagnostic = b""
    with directory(data_root) as root, directory("raw-logs", root) as raw, \
            directory(logs) as destination:
        mount = os.fstat(root).st_dev
        if os.fstat(raw).st_dev != mount:
            return True, diagnostic
        required = ("rustain.stderr.txt", "rustain.stream.jsonl")
        rolling = [
            name for name in os.listdir(raw)
            if re.fullmatch(r"rustain\.log(?:\.\d{4}-\d{2}-\d{2})?", name)
        ]
        for name in (*required, *rolling):
            try:
                with regular(name, raw) as handle:
                    if os.fstat(handle.fileno()).st_dev != mount:
                        failed = True
                        continue
                    content = redact(handle.read(), keys)
                if name == "rustain.stderr.txt":
                    diagnostic = content[-2000:]
                write_file(name, destination, content)
            except (OSError, ValueError):
                failed = True
    return failed, diagnostic


def main(logs, data_root):
    keys = [
        (os.fsencode(value), f"[redacted:{name}]".encode())
        for name, value in os.environ.items()
        if name.endswith("_API_KEY") and len(value) >= 8
    ]
    try:
        failed, diagnostic = publish_logs(data_root, logs, keys)
        sys.stderr.buffer.write(diagnostic)
        sys.stderr.flush()
    except (OSError, ValueError):
        failed = True
    # Only sanitized bytes are ever written to the independent recovery tree.
    recovery = Path(tempfile.mkdtemp(prefix="rustain-recovery.", dir="/dev/shm"))
    try:
        with directory(recovery) as output:
            failed |= collect(data_root, output, keys)
    except (OSError, ValueError):
        failed = True
    try:
        if any(recovery.iterdir()):
            with directory(logs) as root:
                os.mkdir("sessions", mode=0o700, dir_fd=root)
                with directory("sessions", root) as output, directory(recovery) as source:
                    failed |= copy_files(source, output, [], os.fstat(source).st_dev)
    except (OSError, ValueError):
        failed = True
    if failed:
        print(f"run-ask.sh: artifact collection incomplete; sanitized sessions retained at {recovery}", file=sys.stderr)
        return 3
    shutil.rmtree(recovery)
    return 0


if __name__ == "__main__":
    # Never stringify an exception containing a task-controlled path.
    try:
        status = main(*sys.argv[1:])
    except (OSError, ValueError):
        print("run-ask.sh: artifact collection failed", file=sys.stderr)
        status = 3
    sys.exit(status)
