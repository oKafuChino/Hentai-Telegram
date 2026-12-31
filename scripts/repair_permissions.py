"""Repair only managed service directories, without following symlinks."""
import os
import stat
from pathlib import Path

from configure import ENV, ROOT, parse


def repair(root, uid, gid):
    root = Path(root)
    nofollow = getattr(os, "O_NOFOLLOW", 0)
    odir = getattr(os, "O_DIRECTORY", 0)
    nonblock = getattr(os, "O_NONBLOCK", 0)
    if root.is_symlink() or not root.is_dir():
        raise ValueError(f"Not a regular directory: {root}")

    def scan_dir(dfd, rel_label):
        with os.scandir(dfd) as it:
            names = [e.name for e in it if e.name not in (".", "..")]
        for name in names:
            child_rel = f"{rel_label}/{name}"
            try:
                fd = os.open(name, os.O_RDONLY | nofollow | nonblock, dir_fd=dfd)
            except OSError as exc:
                raise ValueError(f"Refusing symlink or unreadable entry: {child_rel}") from exc
            try:
                st = os.fstat(fd)
                if stat.S_ISDIR(st.st_mode):
                    scan_dir(fd, child_rel)
                elif not stat.S_ISREG(st.st_mode):
                    raise ValueError(f"Unsupported file: {child_rel}")
            finally:
                os.close(fd)

    def apply_dir(dfd, rel_label):
        st_dir = os.fstat(dfd)
        os.fchown(dfd, uid, gid)
        os.fchmod(dfd, stat.S_IMODE(st_dir.st_mode) | 0o700)
        with os.scandir(dfd) as it:
            names = [e.name for e in it if e.name not in (".", "..")]
        for name in names:
            child_rel = f"{rel_label}/{name}"
            try:
                fd = os.open(name, os.O_RDONLY | nofollow | nonblock, dir_fd=dfd)
            except OSError as exc:
                raise ValueError(f"Refusing symlink or unreadable entry: {child_rel}") from exc
            try:
                st = os.fstat(fd)
                if stat.S_ISDIR(st.st_mode):
                    apply_dir(fd, child_rel)
                elif stat.S_ISREG(st.st_mode):
                    os.fchown(fd, uid, gid)
                    os.fchmod(fd, stat.S_IMODE(st.st_mode) | 0o600)
                else:
                    raise ValueError(f"Unsupported file: {child_rel}")
            finally:
                os.close(fd)

    root_fd = os.open(root, os.O_RDONLY | odir | nofollow)
    try:
        # Validate the full inventory before changing any owner.
        scan_dir(root_fd, str(root))
        apply_dir(root_fd, str(root))
    finally:
        os.close(root_fd)


def main():
    if os.name != "posix" or os.geteuid() != 0:
        raise SystemExit("Run on Linux through sudo bash repair.sh")
    values = parse(ENV.read_text(encoding="utf-8"))
    uid, gid = int(values.get("APP_UID", "1000")), int(values.get("APP_GID", "1000"))
    if uid <= 0 or gid <= 0:
        raise ValueError("APP_UID/APP_GID must be positive, non-root IDs")
    data = ROOT / "data"
    if data.is_symlink():
        raise ValueError("Refusing symlink data directory")
    for name in ("app", "storage"):
        path = data / name
        if not path.exists():
            path.mkdir(parents=True)
        repair(path, uid, gid)
    print("已修复 data/app 和 data/storage 目录所有者及权限。")


if __name__ == "__main__":
    main()
