"""Embedded node worker. Only parent-generated specifications on stdin.
All durable paths, binaries and digests come from local configuration.
"""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tarfile
import time


def require(ok):
    if not ok:
        raise RuntimeError("precondition")


def run(*args, limit=120):
    return subprocess.run(args, timeout=limit, check=True, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout.decode(errors="replace").strip()


def copy(src, dst):
    if src.is_symlink():
        os.symlink(os.readlink(src), dst)
    elif src.is_dir():
        shutil.copytree(src, dst, symlinks=True)
    else:
        shutil.copy2(src, dst)


def replace(src, dst, tag):
    tmp = dst.with_name("." + dst.name + "." + tag)
    copy(src, tmp)
    tmp.replace(dst)


def stage(src, dst, digest):
    require(src.is_file() and not src.is_symlink())
    shutil.copyfile(src, dst)
    with dst.open("rb") as stream:
        check = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            check.update(block)
    require(check.hexdigest() == digest.lower())
    dst.chmod(0o700)


class Transaction:
    def __init__(self, spec):
        self.dir = Path(spec["dir"])
        self.tag = spec["id"]
        self.backup = self.dir / "history" / self.tag
        self.changes = spec["changes"]
        self.docker = sys.platform.startswith("linux")
        self.win = sys.platform == "win32"
        self.hq = spec["hq"]
        self.cli = []
        self.saved = []
        self.touched = []
        self.stopped = False
        self.switched = False
        self.snapshot_complete = False
        self.app = None
        self.runtime = "codeg" in self.changes or any(k.endswith("_acp") for k in self.changes)
        self.marker = self.dir / "active"

    def record(self, phase):
        tmp = self.backup / "phase.tmp"
        tmp.write_text(phase)
        tmp.replace(self.backup / "phase")

    def prepare(self):
        require(not self.marker.exists())
        self.backup.mkdir(mode=0o700, parents=True, exist_ok=False)
        (self.backup / "plan.json").write_text(json.dumps(self.changes))
        self.record("checking")
        require(self.dir.is_absolute() and not self.dir.is_symlink())
        if not self.win:
            require(self.dir.stat().st_uid == os.getuid() and self.dir.stat().st_mode & 0o022 == 0)
        for key, row in self.changes.items():
            if key.endswith("_acp"):
                continue
            pkg = row["package"]
            if key == "codeg":
                if self.docker:
                    require(self.hq)
                    self.image = "ghcr.io/spacering-net/codeg@sha256:" + pkg["sha256"].lower()
                    run("docker", "image", "inspect", self.image)
                else:
                    self.setup = self.backup / ("setup.exe" if self.win else "codeg.tar.gz")
                    stage(self.dir / self.setup.name, self.setup, pkg["sha256"])
                continue
            dest = Path(row["path"])
            require(dest.is_absolute() and dest.is_file() and os.access(dest.parent, os.W_OK))
            # Preserve the Docker host's npm wrapper. Replace only its native payload.
            if self.docker and key == "codex":
                vendor = Path.home() / ".local/lib/codex-npm/node_modules/@openai"
                choices = [file for subdir in ("bin", "codex")
                           for file in vendor.glob(f"codex-*/vendor/*/{subdir}/codex")
                           if file.is_file() and not file.is_symlink()]
                require(len(choices) == 1 and choices[0].is_file())
                dest = choices[0]
            name = key + (".exe" if self.win else "")
            src = self.backup / name
            stage(self.dir / name, src, pkg["sha256"])
            require(pkg["version"] in [w.lstrip("v") for w in run(src, "--version", limit=15).split()[:2]])
            old = self.backup / ("old-" + key)
            copy(dest, old)
            self.cli.append((src, dest, old))
        if self.runtime:
            self.prepare_runtime()
        (self.backup/"cli.json").write_text(json.dumps({old.name:str(dest) for _,dest,old in self.cli}))
        self.record("ready")

    def prepare_runtime(self):
        home = Path.home()
        codeg = self.changes.get("codeg")
        if self.docker:
            require(self.hq)
            root = Path(os.environ["ONEHALL_CODEG_ROOT"])
            require(root.is_absolute())
            self.ref = root / "image.ref"
            self.data = root / "live/codeg"
            require(self.data.is_dir() and not self.data.is_symlink())
            require(self.data.resolve() not in self.backup.resolve().parents)
            require(self.ref.read_text().strip() == run("docker","inspect","-f","{{.Config.Image}}","onehall-codeg-live"))
            run("docker","image","inspect",self.ref.read_text().strip())
            copy(self.ref, self.backup / "image.ref")
            self.paths = [self.data]
            require(shutil.disk_usage(self.backup).free > 2 * int(run("du","-sk",self.data).split()[0])*1024)
            return
        require(sys.platform in ("win32","darwin"))
        if self.win:
            self.app = Path(os.environ["LOCALAPPDATA"]) / "codeg"
            self.data = Path(os.environ["APPDATA"]) / "app.codeg"
            self.client = self.app / "codeg-cli.exe"
            if codeg:
                require(self.windows_version() == codeg["old"])
        else:
            self.app = Path("/Applications/codeg.app")
            self.data = home / "Library/Application Support/app.codeg"
            self.client = self.app / "Contents/MacOS/codeg-cli"
            if codeg:
                require(hasattr(tarfile, "data_filter"))
                with tarfile.open(self.setup) as archive:
                    archive.extractall(self.backup / "unpack", filter="data")
                self.new_app = self.backup / "unpack/codeg.app"
                run("codesign","--verify","--deep","--strict",self.new_app)
                for app, version in [(self.app, codeg["old"]), (self.new_app, codeg["package"]["version"])]:
                    require(plistlib.loads((app/"Contents/Info.plist").read_bytes())["CFBundleShortVersionString"] == version)
                require(os.access(self.app.parent, os.W_OK))
        require(self.client.is_file() and (self.data/"codeg.db").is_file())
        self.paths = [self.data / ("codeg.db"+suffix) for suffix in ("","-shm","-wal")]
        if "antigravity_acp" in self.changes:
            self.paths.append(self.data / "acp-binaries/antigravity-acp")
        if any(k in self.changes for k in ("claude_code_acp","codex_acp")):
            prefix = Path(os.environ["ONEHALL_ACP_MODULES"])
            require(prefix.is_absolute() and prefix.name == "node_modules" and (prefix/"@agentclientprotocol").is_dir())
            require(prefix.resolve() not in self.backup.resolve().parents)
            self.paths.append(prefix)
            if self.win:
                for name in ("claude-agent-acp","codex-acp"):
                    self.paths.extend(prefix.parent / (name+ext) for ext in ("",".cmd",".ps1"))
            else:
                self.paths.extend(prefix.parent.parent/"bin"/name for name in ("claude-agent-acp","codex-acp"))

    def ps(self, script):
        return run("powershell.exe","-NoProfile","-NonInteractive","-Command","$ErrorActionPreference='Stop';"+script)

    def windows_version(self):
        return self.ps('(Get-Item "$env:LOCALAPPDATA/codeg/codeg.exe").VersionInfo.ProductVersion')

    def stop(self):
        if self.docker:
            run("systemctl","--user","stop","onehall-codeg")
        elif self.win:
            self.ps('Get-Process codeg -ErrorAction SilentlyContinue | Where-Object {$_.Path -eq "$env:LOCALAPPDATA\\codeg\\codeg.exe"} | ForEach-Object { $null=$_.CloseMainWindow(); if(!$_.WaitForExit(30000)){throw "busy"} }')
        else:
            pattern = "^/Applications/codeg[.]app/Contents/MacOS/codeg( |$)"
            subprocess.run(["pkill","-TERM","-f",pattern], check=False)
            for _ in range(30):
                if subprocess.run(["pgrep","-f",pattern],stdout=subprocess.DEVNULL).returncode == 1:
                    break
                time.sleep(1)
            else:
                raise RuntimeError("busy")
        self.stopped = True

    def start(self):
        self.stopped = False
        if self.docker:
            run("systemctl","--user","start","onehall-codeg")
            probe = ["docker","exec","onehall-codeg-live","codeg-cli","agents","--json"]
        else:
            if self.win:
                self.ps('Start-Process "$env:LOCALAPPDATA/codeg/codeg.exe"')
            else:
                run("open","-a",self.app)
            probe = [self.client,"--runtime","desktop","agents","--json"]
        for _ in range(45):
            try:
                run(*probe, limit=5)
                return
            except subprocess.SubprocessError:
                time.sleep(1)
        raise RuntimeError("health")

    def apply(self):
        self.record("applying")
        for src, dest, old in self.cli:
            replace(src, dest, self.tag)
            self.touched.append((dest,old))
        if not self.runtime:
            return
        self.stop()
        for i, path in enumerate(self.paths):
            old = self.backup / ("snapshot-"+str(i))
            require(not path.is_symlink() or not path.is_dir())
            if path.exists() or path.is_symlink():
                copy(path, old)
            self.saved.append((path, old))
        (self.backup/"paths.json").write_text(json.dumps([str(p) for p,_ in self.saved]))
        self.snapshot_complete = True
        if "codeg" in self.changes:
            if self.docker:
                tmp = self.ref.with_name("image.ref."+self.tag)
                tmp.write_text(self.image+"\n")
                tmp.replace(self.ref)
                self.switched = True
            elif self.win:
                copy(self.app, self.backup/"old-app")
                self.switched = True
                run(self.setup, "/S", limit=240)
                require(self.windows_version() == self.changes["codeg"]["package"]["version"])
            else:
                self.previous = self.app.with_name(".codeg-"+self.tag+".app")
                self.app.rename(self.previous)
                self.switched = True
                run("ditto",self.new_app,self.app)
        self.start()
        if self.docker and self.switched:
            require(run("docker","inspect","-f","{{.Config.Image}}","onehall-codeg-live") == self.image)
        self.record("checking-installed")

    def restore(self):
        # A failed backup may have filled the disk. Logging must never block recovery.
        try:
            self.record("restoring")
        except OSError:
            pass
        if self.runtime and self.snapshot_complete:
            if not self.stopped:
                self.stop()
            if self.switched:
                if self.docker:
                    replace(self.backup/"image.ref",self.ref,self.tag)
                else:
                    if self.app.exists():
                        self.app.rename(self.app.with_name(".failed-"+self.tag))
                    if self.win:
                        copy(self.backup/"old-app",self.app)
                    else:
                        self.previous.rename(self.app)
            for path,old in self.saved:
                if path.exists() or path.is_symlink():
                    path.rename(path.with_name(".failed-"+self.tag+"-"+path.name))
                if old.exists() or old.is_symlink():
                    copy(old,path)
        for dest,old in reversed(self.touched):
            replace(old,dest,self.tag)
        if self.stopped:
            self.start()
        self.record("restored")


def main():
    os.umask(0o077)
    tx = Transaction(json.loads(sys.stdin.buffer.readline()))
    tx.prepare()
    with tx.marker.open("x") as f:
        f.write(tx.tag)
    committed = False
    try:
        print("ready",flush=True)
        if sys.stdin.readline().strip() == "apply":
            tx.apply()
            print("applied",flush=True)
            if sys.stdin.readline().strip() == "commit":
                tx.record("committed")
                committed = True
    except Exception:
        pass
    finally:
        if not committed:
            tx.restore()
        tx.marker.unlink()
    print("committed" if committed else "restored",flush=True)


if __name__ == "__main__":
    main()
