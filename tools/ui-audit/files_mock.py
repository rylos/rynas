#!/usr/bin/env python3
"""A tiny stand-in for the files API, for screenshots of the file manager before its backend exists.

    files_mock.py <listen-port> <rynas-web-port> [empty|error|xfer|xferdone|xfererr|denied|photos <folder>]

Listens on 127.0.0.1:<listen-port>: `/api/v1/files/<route>` answers from fake data with SynoFile's
JSON shapes (init, shares, list, stat, jobs, prefs, conns); everything else is forwarded to
rynas-web on <rynas-web-port> (login, session, the UI files). Mode `empty`: no shared folders;
mode `error`: every files route answers 503 `backend_unavailable` (the "unavailable" banner);
mode `xfer`: one running tar.zst compression with bursty speed samples (a pause included), for
the transfer dialog's speed chart (open it with `/files?xfer=last`); mode `denied`: a finished copy
whose only item was refused (`permission_denied`), for the error list and summary; modes
`xferdone` and `xfererr`: the compression ends 25 s after the mock starts, well or with an error
(the transfer window's "Close at the end"); mode `photos <folder>`: one shared folder `Foto`
with a recycle bin, the Photos test library's folder, where `exists` and the jobs `delete`
(into `#recycle/<folders>/<name>`, `Copy #n of <name>` when taken, or for good) and `move`
(a name taken keeps both: `<stem> (2).<ext>`) and `upload` (one chunk, over the file) really
happen, for the Photos Trash and sidecars; there `list`, `stat` and `text` read the folder, `view`
serves its files (with byte ranges: a video seeks) and `thumb` makes a picture of a video (ffmpeg)
or of a PDF's first page (pdftoppm), for Quick Look and the info panel.
Test only: no file is read or written, except in mode `photos` inside the folder given.
"""
import http.client
import http.server
import json
import random
import re
import sys
import time
import urllib.parse

LISTEN, UPSTREAM = int(sys.argv[1]), int(sys.argv[2])
MODE = sys.argv[3] if len(sys.argv) > 3 else "full"
FOTO = sys.argv[4] if MODE == "photos" else None
JOB_ID = [5000]
NOW = int(time.time())
STARTED = time.time() - 75  # the compression has been running for 75 s when the mock starts
MIB = 1 << 20
MOCK_START = time.time()
XFER_TOTAL = 20 * 1024 * MIB


def xfer_samples(upto_ms):
    """Samples [ms since start, bytes, files, verify bytes] as the files worker writes them: one
    every 250 ms, plus forced ones at file boundaries a few ms apart; zstd reads in bursts (big
    blocks, then almost nothing while it compresses), so the instantaneous speed jumps between ~0
    and ~300 MiB/s around a ~95 MiB/s average; paused from 40 s to 46 s (no samples)."""
    rnd = random.Random(7)
    out, t, b, f = [[0, 0, 0, 0]], 0, 0, 0
    while True:
        t += 250
        if 40_000 < t <= 46_000:
            continue
        if t > upto_ms:
            break
        burst = rnd.random() < 0.45
        b += int((rnd.uniform(150, 260) if burst else rnd.uniform(0, 12)) * MIB / 4)
        out.append([t, b, f, 0])
        if rnd.random() < 0.2:  # a file ends: a forced sample right after
            f += 1
            b += int(rnd.uniform(4, 40) * MIB)
            out.append([t + rnd.randint(5, 40), b, f, 0])
    return out


def xfer_job():
    # it keeps running for a minute after the mock starts, then holds (still "running")
    ms = int(min(time.time() - STARTED, 135) * 1000)
    s = xfer_samples(ms)
    done = min(s[-1][1], XFER_TOTAL)
    return {
        "id": 4242, "op": "compress", "state": "running", "source": "nas", "created": NOW - 75, "started": int(STARTED * 1000), "verify": False,
        "info": {"sources": ["/documents/Projects"], "dest": "/documents/Projects.tar.zst"},
        "progress": {"bytes_done": done, "bytes_total": XFER_TOTAL, "files_done": s[-1][2], "files_total": 4100,
                     "dirs": 120, "errors": 0, "verify_bytes": 0, "scanning": False, "phase": "compress", "method": "zstd",
                     "current": "/documents/Projects/render/frames.bin", "current_size": 2 << 30, "current_done": done % (2 << 30)},
        "samples": s, "active_ms": ms - 6000, "errors": [], "msg": "",
    } if MODE == "xfer" or time.time() - MOCK_START < 25 else ended_job(s, ms, done)


def ended_job(s, ms, done):
    """The compression over (modes `xferdone`, `xfererr`)."""
    errs = [{"path": "Projects/locked.bin", "msg": "permission denied", "code": "permission_denied"}] if MODE == "xfererr" else []
    return {
        "id": 4242, "op": "compress", "state": "done", "source": "nas", "created": NOW - 75, "started": int(STARTED * 1000), "finished": int(time.time()), "verify": False,
        "info": {"sources": ["/documents/Projects"], "dest": "/documents/Projects.tar.zst"},
        "progress": {"bytes_done": done, "bytes_total": done, "files_done": s[-1][2], "files_total": s[-1][2], "dirs": 120, "errors": len(errs),
                     "skipped": 0, "verify_bytes": 0, "scanning": False, "phase": "end", "method": "zstd", "current": "", "current_size": 0, "current_done": 0},
        "samples": s, "active_ms": ms - 6000, "errors": errs, "msg": "", "code": "",
    }

def denied_job():
    """A copy into a shared folder the user may not write to: every item refused (mode `denied`)."""
    return {
        "id": 4343, "op": "copy", "state": "done", "source": "nas", "created": NOW - 30, "started": NOW - 30, "finished": NOW - 30,
        "verify": False, "info": {"sources": ["/documents/annual report.pdf"], "dest": "/sistema/reports"},
        "progress": {"bytes_done": 2_480_000, "bytes_total": 2_480_000, "files_done": 1, "files_total": 1, "dirs": 0, "errors": 1,
                     "skipped": 0, "verify_bytes": 0, "scanning": False, "phase": "end", "method": "copy", "current": "",
                     "current_size": 0, "current_done": 0},
        "samples": [[0, 0, 0, 0], [40, 2_480_000, 1, 0]], "active_ms": 40,
        "errors": [{"path": "reports/annual report.pdf", "msg": "you are not allowed to write to the folder “reports”", "code": "permission_denied"}],
        "msg": "complete: 1 errors", "code": "",
    }


SHARES = [{"name": "Foto", "volume": "volume1", "comment": "", "recycle": True, "hidden": False, "encrypted": False, "home": False,
           "free": 1_600_000_000_000, "total": 3_900_000_000_000, "readable": True, "writable": True}] if MODE == "photos" else [] if MODE == "empty" else [
    {"name": "documents", "volume": "volume1", "comment": "Office documents", "recycle": True, "hidden": False, "encrypted": False, "home": False,
     "free": 1_600_000_000_000, "total": 3_900_000_000_000, "readable": True, "writable": True},
    {"name": "photos", "volume": "volume1", "comment": "", "recycle": True, "hidden": False, "encrypted": False, "home": False,
     "free": 1_600_000_000_000, "total": 3_900_000_000_000, "readable": True, "writable": True},
    {"name": "homes", "volume": "volume1", "comment": "", "recycle": False, "hidden": False, "encrypted": False, "home": True,
     "free": 1_600_000_000_000, "total": 3_900_000_000_000, "readable": True, "writable": True},
    {"name": "usbshare1", "volume": "volumeUSB1", "comment": "", "recycle": False, "hidden": False, "encrypted": False, "home": False,
     "removable": True, "free": 20_000_000_000, "total": 64_000_000_000, "readable": True, "writable": True},
]


# the owners' names, sent once beside the entries (uid 4242 has none: the column shows the number)
USERS = {0: "root", 1026: "tester", 1500001: "maria.longsurname-example"}
GROUPS = {0: "root", 100: "users", 1500513: "domain users"}


def entry(name, kind="f", size=0, age=3600, uid=1026, gid=100, **extra):
    # read since (atime) and created before (btime, statx) its last change
    return {"name": name, "kind": kind, "size": size, "mtime": NOW - age, "atime": NOW - age // 2, "btime": NOW - age * 2,
            "mode": 0o40755 if kind == "d" else 0o100644, "uid": uid, "gid": gid, **extra}


def owners(entries):
    return {"users": {str(e["uid"]): USERS[e["uid"]] for e in entries if e["uid"] in USERS},
            "groups": {str(e["gid"]): GROUPS[e["gid"]] for e in entries if e["gid"] in GROUPS}}


FOLDERS = {
    "/documents": [
        entry("#recycle", "d", full=True, uid=0, gid=0), entry("Contracts", "d", age=86400 * 3), entry("Invoices 2026", "d", age=7200),
        entry("Projects", "d", age=86400 * 40, uid=1500001, gid=1500513), entry("annual report.pdf", size=2_480_000, age=600, uid=4242),
        entry("budget.xlsx", size=88_000, age=86400, marks={"tags": ["Red", "Finance", "2026", "Quarterly review"]}),
        entry("notes.md", size=4_200, age=120, marks={"tags": ["Blue"], "rating": 8, "comment": "To read again"}),
        entry("a very long file name that should be truncated with an ellipsis and never widen the pane.txt", size=12_000),
        entry("backup.zip", size=734_000_000, age=86400 * 9), entry("logo.svg", size=7_100, age=86400 * 2),
        entry(".hidden-config", size=310),
    ],
    "/photos": [entry("2025", "d"), entry("2026", "d"), entry("Contracts", "d"), entry("beach.jpg", size=4_100_000, thumb=True), entry("IMG_0001.HEIC", size=2_900_000)],
    # photos with a date taken and songs with tags (media/tags), for the batch rename's tokens
    "/photos/2025": [entry("DSC_0412.JPG", size=6_200_000), entry("DSC_0413.JPG", size=6_100_000), entry("01 intro_take (live).mp3", size=3_900_000),
                     entry("02 second_song.mp3", size=4_400_000), entry("   .txt", size=10)],
}
# a folder of many items of every kind, size and age: the list's groups and its scrolling
FOLDERS["/documents/Invoices 2026"] = [
    entry(f"{'abcdefghijklmnopqrstuvwxyz0_'[i % 28]}{i:03d} invoice.{('pdf', 'jpg', 'mp4', 'txt', 'flac')[i % 5]}",
          size=(0, 900, 40_000, 3_000_000, 300_000_000, 2_000_000_000)[i % 6], age=(i * 7919) % (86400 * 800))
    for i in range(300)
] + [entry(f"Folder {i}", "d", age=i * 86400 * 20) for i in range(6)]
# the Resolution and Duration columns (media/columns): {w, h, d} by path
MEDIA_COLS = {
    "/photos/beach.jpg": {"w": 4032, "h": 3024},
    "/photos/IMG_0001.HEIC": {"w": 4284, "h": 5712},
    "/photos/2025/DSC_0412.JPG": {"w": 6048, "h": 4024},
    "/photos/2025/DSC_0413.JPG": {"w": 4024, "h": 6048},
    "/photos/2025/01 intro_take (live).mp3": {"d": 245.3},
    "/photos/2025/02 second_song.mp3": {"d": 3725.9},
}
# the Git column: a work tree in /documents
GIT_STATES = {"/documents": {"notes.md": "M", "budget.xlsx": "?", "Projects": "A", "backup.zip": "I", "Contracts": "U", "logo.svg": "R"}}
MEDIA_TAGS = {
    "/photos/beach.jpg": {"taken": "2025-08-14 18:02:11", "camera": "Phone 13", "width": 4032, "height": 3024},
    "/photos/2025/DSC_0412.JPG": {"taken": "2025-05-03 14:22:10", "camera": "Camera Z6", "width": 6048, "height": 4024},
    "/photos/2025/DSC_0413.JPG": {"taken": "2025-05-03 14:22:41", "camera": "Camera Z6", "width": 4024, "height": 6048},
    "/photos/2025/01 intro_take (live).mp3": {"title": "Intro", "artist": "The Band", "album": "Live", "track": 1},
    "/photos/2025/02 second_song.mp3": {"title": "Second Song", "artist": "The Band", "album": "Live", "track": 2},
}


def find(path, q):
    """The advanced search over the mock's folders: name words (or * for any), type, minimum size."""
    name = q.get("name", [""])[0].lower()
    kind = q.get("type", ["any"])[0]
    least = int(q.get("min", ["0"])[0] or 0)
    hits = []
    for h in search(path, "*")["hits"] + [x for x in search(path, "")["hits"] if x["kind"] == "d"]:
        if name and not all(w in h["name"].lower() for w in name.split()):
            continue
        if kind == "dir" and h["kind"] != "d" or kind == "file" and h["kind"] == "d" or h["size"] < least:
            continue
        hits.append(h)
    return {"hits": hits, "scanned": 42, "partial": False, **owners(hits)}


def listing(path):
    if path in FOLDERS:
        return {"entries": FOLDERS[path], "writable": True, "space": {"free": 1_600_000_000_000, "total": 3_900_000_000_000}, "recycle": True, **owners(FOLDERS[path])}
    return {"entries": [], "writable": True, "space": None, "recycle": True, "users": {}, "groups": {}}


def search(path, q):
    """Every item of the mock's folders below `path` whose name holds `q` ("*": all files)."""
    hits = []
    for folder, items in FOLDERS.items():
        if folder != path and not folder.startswith(path.rstrip("/") + "/"):
            continue
        rel = folder[len(path):].strip("/")
        hits += [{**e, "dir": rel} for e in items if q == "*" and e["kind"] != "d" or q != "*" and q.lower() in e["name"].lower()]
    return {"hits": hits, "scanned": len(hits), "partial": False, **owners(hits)}


def shares_info():
    # one PC sending btrfs snapshots: the sidebar shows the Backups entry
    return {"shares": SHARES, "user": "tester", "volumes": {"volume1": "Volume 1"}, "hostname": "rynas-test",
            "backups": [{"name": "laptop"}]}


def real(vpath):
    """The folder of `/Foto/...` (mode `photos`), refusing anything outside it."""
    import os.path
    parts = [p for p in vpath.split("/") if p]
    if not parts or parts[0] != "Foto" or any(p in ("..", ".") for p in parts):
        raise ValueError(vpath)
    return os.path.join(FOTO, *parts[1:])


def photos_job(body):
    import os
    j = json.loads(body or b"{}")
    for src in j.get("sources", []):
        path = real(src)
        if j.get("op") == "delete" and j.get("permanent"):
            os.remove(path)
        elif j.get("op") == "delete":
            rel = os.path.relpath(path, FOTO)
            folder, name = os.path.split(os.path.join(FOTO, "#recycle", rel))
            os.makedirs(folder, exist_ok=True)
            target, n = os.path.join(folder, name), 1
            while os.path.exists(target):
                target, n = os.path.join(folder, f"Copy #{n} of {name}"), n + 1
            os.rename(path, target)
        elif j.get("op") == "move":
            dest = real(j["dest"])
            os.makedirs(dest, exist_ok=True)
            name = os.path.basename(path)
            target, n = os.path.join(dest, name), 2
            stem, ext = os.path.splitext(name)
            while os.path.exists(target):
                target, n = os.path.join(dest, f"{stem} ({n}){ext}"), n + 1
            os.rename(path, target)
    JOB_ID[0] += 1
    return {"id": JOB_ID[0]}


def photos_exists(path, body):
    import os
    out = []
    for n in json.loads(body or b"[]"):
        try:
            m = os.lstat(os.path.join(real(path), n))
        except (OSError, ValueError):
            continue
        out.append({"name": n, "size": m.st_size, "mtime": int(m.st_mtime), "dir": os.path.isdir(os.path.join(real(path), n)), "ino": m.st_ino})
    return {"taken": out}


def photos_list(path):
    import os
    folder = real(path)
    out = []
    for n in sorted(os.listdir(folder)):
        m = os.lstat(os.path.join(folder, n))
        d = os.path.isdir(os.path.join(folder, n))
        ext = n.rsplit(".", 1)[-1].lower()
        out.append({**entry(n, "d" if d else "f", 0 if d else m.st_size, int(NOW - m.st_mtime)),
                    **({"thumb": True} if ext in ("pdf", "mp4", "webm", "jpg", "png") else {})})
    return {"entries": out, "writable": True, "space": {"free": 1_600_000_000_000, "total": 3_900_000_000_000}, "recycle": True, **owners(out)}


def photos_thumb(path, big):
    import subprocess
    f = real(path)
    w = "1280" if big else "320"
    if f.lower().endswith(".pdf"):
        cmd = ["pdftoppm", "-f", "1", "-l", "1", "-singlefile", "-jpeg", "-scale-to", w, f]
    else:
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-i", f, "-frames:v", "1", "-vf", f"scale='min({w},iw)':-2", "-f", "image2", "-c:v", "mjpeg", "pipe:1"]
    r = subprocess.run(cmd, capture_output=True, timeout=20)
    return r.stdout if r.returncode == 0 and r.stdout else None


def route(name, q, body=None):
    path = q.get("path", [""])[0]
    if MODE == "photos" and name == "list" and path.startswith("/Foto"):
        return photos_list(path)
    if MODE == "photos" and name == "text":
        with open(real(path), "rb") as f:
            data = f.read(512 * 1024)
        import os
        return {"text": data.decode("utf-8", "replace"), "binary": b"\0" in data[:8192], "size": os.path.getsize(real(path)), "truncated": False}
    if MODE == "photos" and name == "jobs/new":
        return photos_job(body)
    if MODE == "photos" and name == "exists":
        return photos_exists(path, body)
    if MODE == "photos" and name == "upload":
        import os
        target = os.path.join(real(q["dir"][0]), os.path.basename(q["name"][0]))
        with open(target, "wb") as f:
            f.write(body or b"")
        return {"received": len(body or b""), "done": True}
    if name == "init":
        return {"whoami": {"user": "tester", "version": "0.1.0", "setup": True, "daemon": True}, "prefs": {},
                "shares": shares_info(), "conns": {"conns": [], "key": None}}
    if name == "whoami":
        return {"user": "tester", "version": "0.1.0", "setup": True, "daemon": True}
    if name == "shares":
        return shares_info()
    if name == "list":
        return listing(path)
    if name == "search":
        return search(path, q.get("q", [""])[0])
    if name == "find":
        return find(path, q)
    if name == "media/columns":
        paths = json.loads(body or b"{}").get("paths", [])
        lines = []
        for i, p in enumerate(paths):
            v = MEDIA_COLS.get(p)
            if v is None and p.startswith("/documents/Invoices 2026/"):
                v = {"w": 1920, "h": 1080, "d": 61.5} if p.endswith(".mp4") else {"w": 800, "h": 600} if p.endswith(".jpg") else {"d": 200.0} if p.endswith(".flac") else {}
            lines.append(json.dumps({**(v or {}), "i": i}))
        lines.append(json.dumps({"done": True, "partial": False}))
        return ("\n".join(lines) + "\n").encode()
    if name == "marks":
        # tags, rating, comment (user xattrs on the NAS): /photos stands for a file system without them
        change = json.loads(body or b"{}")
        results = []
        for n in change.get("names", []):
            e = next((x for x in FOLDERS.get(path, []) if x["name"] == n), None)
            if e is None or path.startswith("/photos"):
                results.append({"name": n, "error": "this file system does not keep tags", "code": "not_supported", "unsupported": e is not None})
                continue
            m = dict(e.get("marks") or {})
            tags = list(m.get("tags", []))
            if change.get("tags") is not None:
                tags = list(change["tags"])
            if change.get("labels_off"):
                tags = [x for x in tags if x.lower() not in ("red", "orange", "yellow", "green", "blue", "purple", "grey")]
            tags = [x for x in tags if x.lower() not in [r.lower() for r in change.get("remove", [])]]
            tags += [a for a in change.get("add", []) if a.lower() not in [x.lower() for x in tags]]
            m["tags"] = tags
            if "rating" in change:
                m["rating"] = change["rating"]
            if "comment" in change:
                m["comment"] = change["comment"].strip()
            m = {k: v for k, v in m.items() if v}
            if m:
                e["marks"] = m
            else:
                e.pop("marks", None)
            results.append({"name": n, "marks": m})
        return {"results": results}
    if name == "exists" and MODE != "photos":
        names = json.loads(body or b"[]")
        taken = []
        for n in names:
            e = next((x for x in FOLDERS.get(path, []) if x["name"] == n), None)
            if e is not None:
                taken.append({"name": n, "size": e["size"], "mtime": e["mtime"], "dir": e["kind"] == "d", "ino": 1})
        return {"taken": taken}
    if name == "git":
        return {"states": GIT_STATES.get(path, {})}
    if name == "media/tags":
        return {"tags": [MEDIA_TAGS.get(p) for p in json.loads(body or b"{}").get("paths", [])], "partial": False}
    if name == "empties":
        # a folder the mock has no listing for is empty, but "Projects"; "Contracts" holds hidden files only
        ask = json.loads(body or b"{}")
        hidden = ask.get("hidden", False)
        return {"empty": [n for n in ask.get("names", []) if f"{path}/{n}" not in FOLDERS and n != "Projects" and not (n == "Contracts" and hidden)]}
    if name == "stat":
        base = path.rsplit("/", 1)[-1]
        return {**entry(base, size=1000), "owner": "tester", "group": "users"}
    if name == "jobs":
        return {"jobs": [xfer_job()] if MODE in ("xfer", "xferdone", "xfererr") else [denied_job()] if MODE == "denied" else [], "now": int(time.time() * 1000)}
    if name in ("prefs", "conns"):
        return {} if name == "prefs" else {"conns": [], "key": None}
    if MODE == "photos" and name == "media" and re.search(r"\.(mp4|mkv|mov|webm)$", path, re.I):
        # what the NAS's probe answers for a film (Quick Look's technical details)
        return {"container": "mov", "duration": 30.0, "bitrate": 2752, "width": 3840, "height": 2160, "audioTracks": 2, "subtitles": 1,
                "video": {"codec": "hevc", "fps": 29.97, "hdr": "HDR10 (PQ)"}, "audio": {"codec": "aac", "rate": 48000, "channels": "stereo"}}
    if name in ("usage", "media"):
        return {}
    return None


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def answer(self, status, body, ctype="application/json"):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)

    def handle_any(self):
        u = urllib.parse.urlsplit(self.path)
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else None
        if u.path.startswith("/api/v1/files/"):
            if "rynas_session" not in (self.headers.get("Cookie") or "") and "session" not in (self.headers.get("Cookie") or ""):
                return self.answer(401, {"code": "unauthenticated", "message": "no session"})
            if MODE == "error":
                return self.answer(503, {"code": "backend_unavailable", "message": "files worker down (mock)"})
            name, q = u.path[len("/api/v1/files/"):], urllib.parse.parse_qs(u.query)
            if MODE == "photos" and name == "view":
                return self.serve_file(real(q["path"][0]))
            if MODE == "photos" and name == "thumb":
                data = photos_thumb(q["path"][0], q.get("size", [""])[0] == "big")
                return self.answer(200, data, "image/jpeg") if data else self.answer(404, {"code": "not_found", "message": "no thumbnail"})
            out = route(name, q, body)
            if out is None:
                return self.answer(404, {"code": "not_found", "message": "not in the mock"})
            if isinstance(out, bytes):
                return self.answer(200, out, "application/x-ndjson")
            return self.answer(200, out)
        c = http.client.HTTPConnection("127.0.0.1", UPSTREAM, timeout=30)
        headers = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "connection")}
        c.request(self.command, self.path, body=body, headers=headers)
        r = c.getresponse()
        data = r.read()
        self.send_response(r.status)
        for k, v in r.getheaders():
            if k.lower() not in ("transfer-encoding", "connection", "content-length"):
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def serve_file(self, f):
        import mimetypes
        import os
        size = os.path.getsize(f)
        start, end, status = 0, size - 1, 200
        rng = self.headers.get("Range") or ""
        if rng.startswith("bytes="):
            a, _, b = rng[6:].split(",")[0].partition("-")
            start = int(a) if a else max(0, size - int(b))
            end = min(size - 1, int(b)) if a and b else size - 1
            status = 206
        with open(f, "rb") as fh:
            fh.seek(start)
            data = fh.read(end - start + 1)
        ctype = {".srt": "application/x-subrip", ".vtt": "text/vtt"}.get(os.path.splitext(f)[1].lower()) or mimetypes.guess_type(f)[0] or "application/octet-stream"
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Accept-Ranges", "bytes")
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = handle_any


http.server.ThreadingHTTPServer(("127.0.0.1", LISTEN), Handler).serve_forever()
