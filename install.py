#!/usr/bin/env python3

import os
import sys
import stat
import shutil
import platform
import argparse
import subprocess
import time
from pathlib import Path

# Library packages under `stdlib/`, in build order: each one is built with the
# toolchain finding the ones before it beside `havenc` (`dsp` and `audiofile`
# import `std`).
LIBS = ("core", "std", "dsp", "audiofile")
LIB_ARTIFACTS = tuple(f"{pkg}.hvmeta" for pkg in LIBS)

DEFAULT_DEST = Path.home() / ".vestry"

# Library sources are installed under `<dest>/src/<package>/`, mirroring each
# package's `src/` tree, so `<dest>/src/std/vec.hv` is the module `std/vec`.
# Tools that need to show library code (the language server's go-to-definition)
# open these files rather than digging the source back out of the `.hvmeta`.
SRC_DIR = "src"

def remove_tree(path):
    """Delete `path`, including the read-only files `install_sources` leaves."""
    def make_writable_and_retry(func, target, _exc):
        os.chmod(target, stat.S_IWRITE | stat.S_IREAD)
        func(target)
    shutil.rmtree(path, onerror=make_writable_and_retry)

def stale_binaries(dest_dir, bin_name):
    """Old copies `install_binary` renamed aside: `<bin>.<stamp>.old`."""
    return dest_dir.glob(f"{bin_name}.*.old")

def install_binary(src_file, dest_file):
    """Copy `src_file` over `dest_file`, even while `dest_file` is running.

    Windows refuses to overwrite a running executable - `haven-lsp` stays up as
    long as an editor has a haven file open - but it does allow renaming one.
    So when the copy is refused, the running binary is renamed aside to
    `<bin>.<stamp>.old` and the new one copied into its place; the process
    keeps running from the renamed file until it exits. Leftovers from earlier
    installs are deleted first, and any still in use are left for next time.
    """
    for stale in stale_binaries(dest_file.parent, dest_file.name):
        try:
            stale.unlink()
        except OSError:
            pass  # still running; a later install will get it
    if os.name != "nt":
        # POSIX refuses to write into a running executable too (ETXTBSY, an
        # OSError, not the PermissionError Windows raises), but it lets a rename
        # replace the directory entry: the running process keeps its old inode,
        # and the next launch gets the new file. Copy beside it, then swap.
        tmp = dest_file.with_name(f".{dest_file.name}.{time.time_ns()}.tmp")
        try:
            shutil.copy2(src_file, tmp)
            os.replace(tmp, dest_file)
        finally:
            tmp.unlink(missing_ok=True)
        return None
    try:
        shutil.copy2(src_file, dest_file)
        return None
    except PermissionError:
        if not dest_file.exists():
            raise
    aside = dest_file.with_name(f"{dest_file.name}.{time.time_ns()}.old")
    dest_file.rename(aside)
    try:
        shutil.copy2(src_file, dest_file)
    except Exception:
        aside.rename(dest_file)  # put the working binary back
        raise
    return aside

def install_sources(dest_dir, pkg):
    """Replace `<dest>/src/<pkg>/` with a fresh copy of `stdlib/<pkg>/src/`.

    The old copy is removed first so a module deleted from the library does not
    linger. The files are made read-only: they are what the editor jumps to for
    library code, and an edit there would change nothing the compiler sees.
    """
    src = Path("stdlib") / pkg / "src"
    out = dest_dir / SRC_DIR / pkg
    try:
        if out.exists():
            remove_tree(out)
        shutil.copytree(src, out)
        for f in out.rglob("*"):
            if f.is_file():
                os.chmod(f, stat.S_IREAD)
        print(f"Installed {pkg} sources to {out}")
        return True
    except Exception as e:
        print(f"Failed to install {pkg} sources: {e}")
        return False

def build_lib(source_dir, dest_dir, pkg, artifact, env=None):
    exe_ext = ".exe" if platform.system() == "Windows" else ""
    vestry = (source_dir / f"vestry{exe_ext}").resolve()
    havenc = (source_dir / f"havenc{exe_ext}").resolve()
    if not vestry.exists() or not havenc.exists():
        print(f"Warning: {vestry} or its sibling {havenc.name} not found; cannot build "
              f"{artifact}. Programs will need $HAVEN_STD or --dep.")
        return False
    pkg_dir = (Path("stdlib") / pkg).resolve()
    result = subprocess.run([str(vestry), "build"], cwd=str(pkg_dir), env=env,
                            encoding="utf-8", capture_output=True, text=True)
    if result.returncode != 0:
        print(f"Failed to build {artifact}:\n{result.stderr}")
        return False
    else:
        print(result.stdout, end="")
    built = pkg_dir / ".vestry" / "target" / artifact
    if not built.exists():
        print(f"Failed to build {artifact}: `vestry build` produced no artifact "
              f"at {built}.")
        return False
    out = dest_dir / artifact
    try:
        shutil.copy2(built, out)
        print(f"Built and installed {artifact} to {out}")
        return True
    except Exception as e:
        print(f"Failed to install {artifact}: {e}")
        return False

def main():
    sys.stdout.reconfigure(encoding="utf-8")

    parser = argparse.ArgumentParser(description="Manage Haven toolchain binaries.")
    parser.add_argument("--debug", action="store_true", help="Copy debug builds instead of release.")
    parser.add_argument("--path", type=str, help="Destination directory (default: ~/.vestry, created if missing).")
    parser.add_argument("--uninstall", action="store_true", help="Delete the binaries instead of installing them.")
    args = parser.parse_args()

    is_windows = platform.system() == "Windows"
    exe_ext = ".exe" if is_windows else ""
    binaries = [
        f"vestry{exe_ext}",
        f"havenc{exe_ext}",
        f"havendoc{exe_ext}",
        f"haven-lsp{exe_ext}",
    ]

    # Handle uninstall
    if args.uninstall:
        dest_dir = Path(args.path).expanduser().resolve() if args.path else DEFAULT_DEST
        if not dest_dir.exists():
            print(f"Error: The path '{dest_dir}' does not exist.")
            sys.exit(1)
        dirs_to_check = [dest_dir]
        print(f"Checking for binaries in: {dest_dir}")

        removed_any = False
        for d in dirs_to_check:
            if not d.is_dir(): continue
            for bin_name in binaries + list(LIB_ARTIFACTS):
                target_file = d / bin_name
                if target_file.exists():
                    try:
                        target_file.unlink()
                        print(f"Deleted {target_file}")
                        removed_any = True
                    except Exception as e:
                        print(f"Failed to delete {target_file}: {e}")
            for bin_name in binaries:
                for stale in stale_binaries(d, bin_name):
                    try:
                        stale.unlink()
                        print(f"Deleted {stale}")
                        removed_any = True
                    except Exception as e:
                        print(f"Failed to delete {stale}: {e}")

        src_root = dest_dir / SRC_DIR
        for package in LIBS:
            target_dir = src_root / package
            if target_dir.is_dir():
                try:
                    remove_tree(target_dir)
                    print(f"Deleted {target_dir}")
                    removed_any = True
                except Exception as e:
                    print(f"Failed to delete {target_dir}: {e}")
        if src_root.is_dir() and not any(src_root.iterdir()):
            src_root.rmdir()

        if not removed_any:
            print("No binaries found to remove.")

    # Handle installation
    else:
        build_type = "debug" if args.debug else "release"
        source_dir = Path("target") / build_type

        # Build the binaries
        print(f"Building {build_type} binaries...")
        result = subprocess.run(
            ["cargo", "build",
            "--bin", "vestry",
            "--bin", "havenc",
            "--bin", "havendoc",
            "--bin", "haven-lsp"]
            + (["--release"] if not args.debug else []),
            encoding="utf-8", text=True)
        if result.returncode != 0:
            print(f"Failed to build binaries:\n{result.stderr}")
            sys.exit(1)

        # Default to `~/.vestry` (created if missing); `--path` overrides it.
        # `havenc` discovers `std.hvmeta` beside its own binary, so the binaries
        # and the stdlib artifacts live together in one directory.
        dest_dir = Path(args.path).expanduser().resolve() if args.path else DEFAULT_DEST
        try:
            dest_dir.mkdir(parents=True, exist_ok=True)
        except Exception as e:
            print(f"Error: could not create the destination '{dest_dir}': {e}")
            sys.exit(1)
        if not os.access(dest_dir, os.W_OK):
            print(f"Error: You do not have write permissions for '{dest_dir}'.")
            sys.exit(1)

        print(f"Targeting directory: {dest_dir}")

        for bin_name in binaries:
            src_file = source_dir / bin_name
            if src_file.exists():
                dest_file = dest_dir / bin_name
                try:
                    aside = install_binary(src_file, dest_file)
                    print(f"Copied {bin_name} to {dest_file}")
                    if aside is not None:
                        print(f"  (the old {bin_name} is still running; it was moved to "
                              f"{aside.name} and is deleted on a later install. "
                              f"Restart whatever runs it to pick up the new one.)")
                except Exception as e:
                    print(f"Failed to copy {bin_name}: {e}")
            else:
                print(f"Warning: {src_file} not found in {source_dir}. Skipping.")

        # Build with the binaries just installed in `dest_dir`: `havenc` finds the
        # libraries beside itself, so each package sees the ones installed before
        # it, not whatever stale `.hvmeta` sits in `target/<profile>/`.
        # Each package's sources go in only once its artifact built, so the
        # installed sources always match the installed `.hvmeta`.
        for package, artifact in zip(LIBS, LIB_ARTIFACTS):
            if not build_lib(dest_dir, dest_dir, package, artifact):
                sys.exit(1)
            if not install_sources(dest_dir, package):
                sys.exit(1)

        # `~/.vestry` is not on `PATH` by default; nudge the user to add it.
        path_dirs = os.environ.get("PATH", "").split(os.pathsep)
        if str(dest_dir) not in path_dirs:
            print(f"\nAdd {dest_dir} to your PATH to run vestry/havenc directly, e.g.:")
            print(f'  export PATH="{dest_dir}:$PATH"')

if __name__ == "__main__":
    main()
