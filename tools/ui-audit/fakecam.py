"""Fake IP cameras for the surveillance plugin's test bench (docs/surveillance/01-architecture.md §16).

One process emulates N cameras, each on its own HTTP port (base, base+1, ...):

    python3 -I tools/ui-audit/fakecam.py --port 18780 --cameras foscam,abus,onvif [--wsd [3702]]
    python3 -I tools/ui-audit/fakecam.py --selftest

Camera kinds (what the maintainer's real cameras answer, research/cameras-and-events.md):
- `foscam`: Foscam FI98xx CGI `/cgi-bin/CGIProxy.fcgi?cmd=...&usr=..&pwd=..` (getDevState,
  getDevInfo, getProductModelName, getPortInfo, getMotionDetectConfig, snapPicture2; results
  `<CGI_Result><result>N</result>` with 0 ok, -1 credentials missing, -2 bad user/password,
  -3 unknown command); ONVIF device and media **without** an event service, as on that firmware.
- `abus`: ABUS TVIP11561 / Hikvision ISAPI (`/ISAPI/System/deviceInfo`, `/ISAPI/Streaming/channels`,
  `/ISAPI/Streaming/channels/101/picture`, `/ISAPI/Event/triggers`,
  `/ISAPI/Event/notification/alertStream`: HTTP Digest (Basic also accepted), a long-lived
  multipart/mixed answer with one EventNotificationAlert per part: VMD and PIR `active` pulses
  every second while on, `inactive` at the end, `videoloss inactive` heartbeats); ONVIF with events.
- `onvif`: a generic ONVIF Profile S camera: device_service, media_service, events_service
  (CreatePullPointSubscription, PullMessages long poll with
  `tns1:RuleEngine/CellMotionDetector/Motion` IsMotion, Renew, Unsubscribe, at most 10 pull points).
Each camera has a device name set on it ("Front door", "Garden", "Driveway"; " 2" for a second of
a kind): Foscam `devName` (URL-encoded, as the firmware sends it), ISAPI `deviceName`, ONVIF
`GetScopes` and WS-Discovery `onvif://www.onvif.org/name/...` (percent-encoded; not on the
Foscam, whose real scopes have no name).

ONVIF: GetSystemDateAndTime needs no login (Foscam also answers GetDeviceInformation,
GetCapabilities and GetServices without one, as measured); everything else needs a
WS-UsernameToken (PasswordDigest or PasswordText) whose Created lies within 5 min of the
camera's clock (`clock` offset: a client that ignores the offset measured with
GetSystemDateAndTime fails), or HTTP Digest. XAddrs and stream URIs carry the host the client
used (Host header) unless the `wronghost` quirk announces 192.0.2.10 (NAT, VPN, tunnels).

Test credentials only: user `bench`, password `bench-pass` (constants below, never real ones).

Control API (no auth, on every camera port; GET works too):
    POST /_ctl                                  state of every camera (JSON)
    POST /_ctl/<cam>                            state of one: motion, pull points, open streams
    POST /_ctl/<cam>/motion?on=1[&kind=vmd|pir][&secs=5]   motion on/off (secs: off again later)
    POST /_ctl/<cam>/drop                       reset every open stream / pending PullMessages
    POST /_ctl/<cam>/reboot                     drop + forget pull points + motion off
    POST /_ctl/<cam>/flood?n=20[&kind=vmd][&gap=0.05]      n on/off pairs, answers when done
    POST /_ctl/<cam>/fault?mode=none|wrongpass|slow|reset[&delay=5]
    POST /_ctl/<cam>/clock?offset=1740          camera clock = real clock + offset seconds
    POST /_ctl/<cam>/quirk?set=a,b              (empty clears) noinactive: ISAPI never sends
         `inactive`; stall: the alertStream stays open but goes silent (no heartbeats);
         xmixed: multipart/x-mixed-replace; ns10: ISAPI XML in the ver10 namespace; nocenter:
         /ISAPI/Event/triggers without "notify surveillance center"; motionoff: Foscam motion
         detection disabled (motionDetectAlarm 0, isEnable 0); motionalarm: ONVIF topic
         tns1:VideoSource/MotionAlarm (State) instead of CellMotionDetector (IsMotion);
         wronghost: XAddrs and URIs name 192.0.2.10; rtsphttp: the Foscam's getPortInfo names
         its web port as mediaPort and no rtspPort, as the FI98xx firmwares do; rtspdead (Foscam,
         with rtsphttp): RTSP on the web port is closed at once while the CGI answers, until the
         camera is restarted (what a real FI98xx did on 2026-12-15)
    POST /_ctl/<cam>/heartbeat?secs=5           ISAPI heartbeat interval
    POST /_ctl/<cam>/rebootsecs?secs=3          how long a restart command takes the camera down

Restart commands (counted in the state's "reboots"): Foscam CGI rebootSystem, ISAPI
PUT /ISAPI/System/reboot, ONVIF SystemReboot. The camera answers, then every connection is
reset for rebootsecs (default 3) seconds; the restart clears the rtspdead quirk, drops the
streams and forgets the pull points.

Faults: `wrongpass` (the camera's password was changed: bench-pass is refused everywhere),
`slow` (every answer waits `delay` s), `reset` (every connection is reset without an answer).
Start-up equivalents: --fault abus=reset, --clock-offset foscam=1740, --quirk abus=noinactive.

WS-Discovery (--wsd [port], default 3702): answers a unicast Probe on UDP with one ProbeMatches
per ONVIF camera (types and scopes like the real ones: Foscam without a Profile scope, ABUS
Profile/Streaming and Profile/G).
--wsd-multicast PORT joins 239.255.255.250 and answers Probes sent to the group on PORT too.

RTSP: `--rtsp-relay PORT --stream main=UDPPORT:SDPFILE ...` turns this script into the small
RTSP server of fakecam-rtsp.sh (RTP over TCP interleaved, Digest, fan-out of the RTP that ffmpeg
sends to UDPPORT, the packets since the last key frame sent first). Camera paths are aliases:
/videoMain /Streaming/Channels/101 /main -> main, /videoSub /Streaming/Channels/102 /sub -> sub,
/h265/main -> main265. --rtsp-port (default 18554) is what the cameras announce (ISAPI
`/ISAPI/Security/adminAccesses` protocol RTSP `portNo`, the channels' `rtspPortNo`, ONVIF
GetStreamUri, the Foscam getPortInfo). A Foscam also serves RTSP on its HTTP port, as the FI98xx
do: a connection whose first line ends in RTSP/1.0 is passed to the relay on --rtsp-port.

Only plain python3; binds 127.0.0.1 by default (--bind).
"""
import argparse
import base64
import collections
import datetime
import hashlib
import hmac
import http.client
import http.server
import json
import os
import queue
import re
import secrets
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import xml.etree.ElementTree as ET

USER, PASSWORD = "bench", "bench-pass"   # test-only credentials of the fake cameras
CHANGED_PASSWORD = "changed-on-the-camera"  # fault wrongpass: what the camera expects instead
NAT_HOST = "192.0.2.10"                  # quirk wronghost (TEST-NET-1, never routed)
MAX_PULLPOINTS = 10
QUIRKS = {"noinactive", "stall", "xmixed", "ns10", "nocenter", "motionoff", "motionalarm", "wronghost", "rtsphttp", "rtspdead"}

# 64x36 testsrc2 frame, the snapshot when ffmpeg is missing
TINY_JPEG = base64.b64decode(
    "/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgUFBcUFxsbGxsbGyAeICEhISAgICAhISEkJCQqKiok"
    "JCQhISQkKCgqKi4vLisrKisvLzIyMjw8OTlGRkhWVmf/xAB8AAEBAQEBAAAAAAAAAAAAAAAEAwUGBwEBAQEAAAAAAAAAAAAAAAAA"
    "BAYFEAABAwIEBQQDAQEAAAAAAAABAhESAANBUSExEwRhMhQzIoGxQlJxIwURAAECBQMDBQEBAQAAAAAAAAECEQAhAzEEMhJBcXJh"
    "IrLB8IGSYlL/wAARCAAkAEADASIAAhEAAxEA/9oADAMBAAIRAxEAPwDy4m8u4pKMA/4gAAOSSdAP6a0rS+ctqKQWJSFfhGLPKXa3"
    "V2qtsg+ShpqVwlBDsVhBdQBzbLXKttKk+NwI+/v4LmUeJOL5xw7ulZeXlqyFepLh5AndtCmLzaQtYCV4pq9EFFWmpRKSS44VtVIN"
    "MPKV+kZ453nLNwOtizj22yCCNwWIIrXR/wBPn1lk3X0fstAADEkpYVj3DHxkBraklaokvw5KdMiemeuYpNouL6Sy1KKSwPfFTqYj"
    "plrlWCpNMhzTp/yP+mfpzeMCjRRTJSmQd2Ep7AWly8rRwvBvzhHWM90xizyk8Y9XbCrpVf5ckH2uEn8SCDsQQ4I6iuykjxfHh/p6"
    "nAkZQ4s4P+0MO7pWRcMU8sgNaWlS1RUX4QWuSJE5DUvrmKuk5+QssVKbcRqMwASF6j6SQ1iP9RpJpCmoKSogs7jgmW2wm3kHxE7H"
    "Mc0pfsVqATshgG1JJDAf2t7yuflGesZbW2j+0mi3V6zOXL+ShTXFqUlTA+pFZKokZjUNrkK6B0+PwY+/v4Tl48SUXzjh3dKz6uVV"
    "CmmZpFyZEPuuJB2sB5gORjU8he6r6iESKpuyiyA6TM3kT0jzi/6ivj6FSRjVb/qK+PoVJGNFGgdBGlnXrd598OTuKdQU7inUVUTV"
    "LT+xx1KRjRaUjGrg2hdPUPvEOTvTaEnem0FUCytY7fkwS/6ivj6FSRjVb/qK+PoVJGNT40DoIp869bvPvhydxTqCncU6iqiapaf2"
    "OOpSMaLSkY1cG0Lp6h94hyd6bQk702gqgWVrHb8mP//Z")


def b(s):
    return s.encode() if isinstance(s, str) else s


def md5(s):
    return hashlib.md5(b(s)).hexdigest()


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def local(tag):
    return tag.rsplit("}", 1)[-1]


def find_local(el, name):
    for e in el.iter():
        if local(e.tag) == name:
            return e
    return None


def text_local(el, name, default=""):
    e = find_local(el, name)
    return (e.text or "").strip() if e is not None else default


def parse_duration(s, default=60.0):
    """ONVIF xs:duration (PT60S, PT1M30S) or an absolute time; seconds from now."""
    s = (s or "").strip()
    if not s:
        return default
    m = re.fullmatch(r"P(?:(\d+)D)?(?:T(?:(\d+)H)?(?:(\d+)M)?(?:([\d.]+)S)?)?", s)
    if m:
        d, h, mi, sec = m.groups()
        return int(d or 0) * 86400 + int(h or 0) * 3600 + int(mi or 0) * 60 + float(sec or 0)
    try:
        return datetime.datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() - time.time()
    except ValueError:
        return default


def parse_auth_params(value):
    return {k: q if q else t for k, q, t in re.findall(r'(\w+)\s*=\s*(?:"([^"]*)"|([^\s,]+))', value)}


class Nonces:
    """Server nonces for HTTP/RTSP Digest, valid 5 minutes."""

    def __init__(self):
        self.lock, self.items = threading.Lock(), {}

    def new(self):
        n = secrets.token_hex(16)
        with self.lock:
            now = time.time()
            self.items = {k: v for k, v in self.items.items() if now - v < 300}
            self.items[n] = now
        return n

    def valid(self, n):
        with self.lock:
            t = self.items.get(n)
            return t is not None and time.time() - t < 300


def check_digest(nonces, method, header, realm, password):
    """True when `header` (an Authorization value) is a correct Digest (MD5) for USER/password."""
    if not header.lower().startswith("digest "):
        return False
    p = parse_auth_params(header[7:])
    if p.get("username") != USER or p.get("realm") != realm or not nonces.valid(p.get("nonce", "")):
        return False
    ha1 = md5(f"{USER}:{realm}:{password}")
    ha2 = md5(f"{method}:{p.get('uri', '')}")
    if p.get("qop"):
        want = md5(f"{ha1}:{p['nonce']}:{p.get('nc', '')}:{p.get('cnonce', '')}:{p['qop']}:{ha2}")
    else:
        want = md5(f"{ha1}:{p['nonce']}:{ha2}")
    return hmac.compare_digest(want, p.get("response", ""))


def check_basic(header, password):
    if not header.lower().startswith("basic "):
        return False
    try:
        u, _, pw = base64.b64decode(header[6:].strip()).decode().partition(":")
    except ValueError:
        return False
    return u == USER and hmac.compare_digest(pw, password)


# ---------------------------------------------------------------- camera model

PROFILES = {  # kind -> (manufacturer, model, firmware, realm, streams [(token, role, path, w, h, kbps)])
    "foscam": ("Foscam", "FI9831W", "2.11.1.120_p5", "Foscam IPCam Living Video",
               [("Profile_1", "main", "/videoMain", 1280, 720, 2048), ("Profile_2", "sub", "/videoSub", 640, 360, 512)]),
    "abus": ("ABUS", "TVIP11561", "V5.5.82 build 190220", "TVIP11561",
             [("Profile_1", "main", "/Streaming/Channels/101", 1280, 720, 2048),
              ("Profile_2", "sub", "/Streaming/Channels/102", 640, 360, 512)]),
    "onvif": ("BenchCam", "ONVIF-S", "1.0.0", "onvif-bench",
              [("Profile_1", "main", "/main", 1280, 720, 2048), ("Profile_2", "sub", "/sub", 640, 360, 512)]),
}


# kind -> the name set on the camera (Foscam devName, ISAPI deviceName, ONVIF name scope); a
# second camera of a kind gets " 2" and so on
DEVICE_NAMES = {"foscam": "Front door", "abus": "Garden", "onvif": "Driveway"}


class Cam:
    def __init__(self, name, kind, index, port, rtsp_port, number=1):
        self.name, self.kind, self.index, self.port, self.rtsp_port = name, kind, index, port, rtsp_port
        self.manufacturer, self.model, self.firmware, self.realm, self.streams = PROFILES[kind]
        self.device_name = DEVICE_NAMES[kind] + ("" if number == 1 else f" {number}")
        self.events_service = kind != "foscam"
        self.cond = threading.Condition()
        self.state = {"vmd": False, "pir": False}
        self.log = collections.deque(maxlen=4000)  # (seq, kind, on, real time)
        self.seq = 0
        self.gen = 0            # bumped by drop: open streams and long polls reset
        self.fault, self.delay, self.clock = "none", 5.0, 0.0
        self.quirks, self.heartbeat = set(), 5.0
        self.subs = {}          # id -> {"cursor", "until" (real time), "init"}
        self.streams_open = 0
        self.requests = 0
        self.nonces = Nonces()
        self.timers = {}
        self.reboots, self.down_until, self.reboot_secs = 0, 0.0, 3.0
        self.relays = set()  # RTSP relayed from the web port (rtsphttp): closed by drop
        self.uuid = uuid.uuid5(uuid.NAMESPACE_DNS, f"fakecam-{name}.bench")

    def now(self):
        return time.time() + self.clock

    def password(self):
        return CHANGED_PASSWORD if self.fault == "wrongpass" else PASSWORD

    def emit(self, kind, on):
        with self.cond:
            self.seq += 1
            self.state[kind] = on
            self.log.append((self.seq, kind, on, time.time()))
            self.cond.notify_all()

    def set_motion(self, kind, on, secs=None):
        t = self.timers.pop(kind, None)
        if t:
            t.cancel()
        self.emit(kind, on)
        if on and secs:
            t = threading.Timer(secs, self.emit, (kind, False))
            t.daemon = True
            self.timers[kind] = t
            t.start()

    def drop(self, forget=False):
        with self.cond:
            self.gen += 1
            if forget:
                self.subs.clear()
                self.state = {"vmd": False, "pir": False}
            self.cond.notify_all()
            relays = list(self.relays)
        for r in relays:
            try:
                r.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def reboot(self):
        """A restart command: answered, then down for reboot_secs; the RTSP fault goes."""
        with self.cond:
            self.reboots += 1
            self.quirks.discard("rtspdead")
            self.down_until = time.time() + self.reboot_secs
        self.drop(forget=True)

    def down(self):
        return time.time() < self.down_until

    def info(self):
        with self.cond:
            now = time.time()
            return {"name": self.name, "device_name": self.device_name, "kind": self.kind, "port": self.port, "rtsp_port": self.rtsp_port,
                    "motion": self.state["vmd"], "pir": self.state["pir"], "fault": self.fault,
                    "delay": self.delay, "clock_offset": self.clock, "quirks": sorted(self.quirks),
                    "heartbeat": self.heartbeat, "events": self.seq, "requests": self.requests,
                    "streams_open": self.streams_open, "reboots": self.reboots,
                    "down": round(max(0.0, self.down_until - now), 1),
                    "pullpoints": {k: round(v["until"] - now, 1) for k, v in self.subs.items()}}


CAMS = collections.OrderedDict()


# ---------------------------------------------------------------- ONVIF SOAP

NS = {
    "s": "http://www.w3.org/2003/05/soap-envelope", "tds": "http://www.onvif.org/ver10/device/wsdl",
    "trt": "http://www.onvif.org/ver10/media/wsdl", "tt": "http://www.onvif.org/ver10/schema",
    "tev": "http://www.onvif.org/ver10/events/wsdl", "wsnt": "http://docs.oasis-open.org/wsn/b-2",
    "wsa": "http://www.w3.org/2005/08/addressing", "tns1": "http://www.onvif.org/ver10/topics",
    "ter": "http://www.onvif.org/ver10/error", "wsrf-rw": "http://docs.oasis-open.org/wsrf/rw-2",
}
XMLNS = " ".join(f'xmlns:{k}="{v}"' for k, v in NS.items())
PRE_AUTH = {"GetSystemDateAndTime"}
PRE_AUTH_FOSCAM = PRE_AUTH | {"GetDeviceInformation", "GetCapabilities", "GetServices"}


def envelope(body, action=""):
    head = f"<s:Header><wsa:Action>{action}</wsa:Action></s:Header>" if action else ""
    return f'<?xml version="1.0" encoding="UTF-8"?>\n<s:Envelope {XMLNS}>{head}<s:Body>{body}</s:Body></s:Envelope>'


def fault(code, sub, reason):
    return envelope(f'<s:Fault><s:Code><s:Value>s:{code}</s:Value><s:Subcode><s:Value>{sub}</s:Value></s:Subcode>'
                    f'</s:Code><s:Reason><s:Text xml:lang="en">{reason}</s:Text></s:Reason></s:Fault>')


def wsse_ok(cam, root):
    tok = find_local(root, "UsernameToken")
    if tok is None:
        return False
    user, pw_el = text_local(tok, "Username"), find_local(tok, "Password")
    if user != USER or pw_el is None:
        return False
    pw, ptype = (pw_el.text or "").strip(), pw_el.get("Type", "")
    created = text_local(tok, "Created")
    if created:
        try:
            ts = datetime.datetime.fromisoformat(created.replace("Z", "+00:00")).timestamp()
        except ValueError:
            return False
        if abs(ts - cam.now()) > 300:
            return False
    if ptype.endswith("#PasswordText"):
        return hmac.compare_digest(pw, cam.password())
    try:
        nonce = base64.b64decode(text_local(tok, "Nonce"))
    except ValueError:
        return False
    want = base64.b64encode(hashlib.sha1(nonce + b(created) + b(cam.password())).digest()).decode()
    return hmac.compare_digest(want, pw)


def onvif_answer(cam, h, root, path):
    """(status, xml) for one ONVIF request."""
    body = find_local(root, "Body")
    if body is None or len(body) == 0:
        return 400, fault("Sender", "ter:WellFormed", "No body")
    op_el = body[0]
    op = local(op_el.tag)
    pre = PRE_AUTH_FOSCAM if cam.kind == "foscam" else PRE_AUTH
    if op not in pre and not (wsse_ok(cam, root) or
                              check_digest(cam.nonces, "POST", h.headers.get("Authorization", ""), cam.realm, cam.password())):
        return 400, fault("Sender", "ter:NotAuthorized", "Sender not Authorized")
    base = f"http://{h.xhost()}:{cam.port}"
    if op == "SystemReboot":
        cam.reboot()
        return 200, envelope("<tds:SystemRebootResponse><tds:Message>Rebooting in 30 seconds</tds:Message></tds:SystemRebootResponse>")
    if op == "GetSystemDateAndTime":
        t = time.gmtime(cam.now())
        return 200, envelope(
            "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime><tt:DateTimeType>NTP</tt:DateTimeType>"
            "<tt:DaylightSavings>false</tt:DaylightSavings><tt:TimeZone><tt:TZ>CET-1CEST,M3.5.0,M10.5.0/3</tt:TZ></tt:TimeZone>"
            f"<tt:UTCDateTime><tt:Time><tt:Hour>{t.tm_hour}</tt:Hour><tt:Minute>{t.tm_min}</tt:Minute><tt:Second>{t.tm_sec}</tt:Second></tt:Time>"
            f"<tt:Date><tt:Year>{t.tm_year}</tt:Year><tt:Month>{t.tm_mon}</tt:Month><tt:Day>{t.tm_mday}</tt:Day></tt:Date></tt:UTCDateTime>"
            "</tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>")
    if op == "GetDeviceInformation":
        return 200, envelope(
            f"<tds:GetDeviceInformationResponse><tds:Manufacturer>{cam.manufacturer}</tds:Manufacturer><tds:Model>{cam.model}</tds:Model>"
            f"<tds:FirmwareVersion>{cam.firmware}</tds:FirmwareVersion><tds:SerialNumber>BENCH{cam.index:04d}</tds:SerialNumber>"
            "<tds:HardwareId>1.4.1.10</tds:HardwareId></tds:GetDeviceInformationResponse>")
    if op == "GetScopes":
        items = "".join(f"<tt:Scopes><tt:ScopeDef>Fixed</tt:ScopeDef><tt:ScopeItem>{s}</tt:ScopeItem></tt:Scopes>" for s in scopes_of(cam).split())
        return 200, envelope(f"<tds:GetScopesResponse>{items}</tds:GetScopesResponse>")
    if op == "GetCapabilities":
        ev = (f"<tt:Events><tt:XAddr>{base}/onvif/events_service</tt:XAddr><tt:WSSubscriptionPolicySupport>true</tt:WSSubscriptionPolicySupport>"
              "<tt:WSPullPointSupport>true</tt:WSPullPointSupport><tt:WSPausableSubscriptionManagerInterfaceSupport>false"
              "</tt:WSPausableSubscriptionManagerInterfaceSupport></tt:Events>") if cam.events_service else ""
        return 200, envelope(
            f"<tds:GetCapabilitiesResponse><tds:Capabilities><tt:Device><tt:XAddr>{base}/onvif/device_service</tt:XAddr></tt:Device>{ev}"
            f"<tt:Media><tt:XAddr>{base}/onvif/media_service</tt:XAddr><tt:StreamingCapabilities><tt:RTPMulticast>false</tt:RTPMulticast>"
            "<tt:RTP_TCP>true</tt:RTP_TCP><tt:RTP_RTSP_TCP>true</tt:RTP_RTSP_TCP></tt:StreamingCapabilities></tt:Media>"
            "</tds:Capabilities></tds:GetCapabilitiesResponse>")
    if op == "GetServices":
        svc = [("http://www.onvif.org/ver10/device/wsdl", "device_service", 2, 40),
               ("http://www.onvif.org/ver10/media/wsdl", "media_service", 2, 40)]
        if cam.events_service:
            svc.append(("http://www.onvif.org/ver10/events/wsdl", "events_service", 2, 40))
        items = "".join(f"<tds:Service><tds:Namespace>{n}</tds:Namespace><tds:XAddr>{base}/onvif/{p}</tds:XAddr>"
                        f"<tds:Version><tt:Major>{ma}</tt:Major><tt:Minor>{mi}</tt:Minor></tds:Version></tds:Service>"
                        for n, p, ma, mi in svc)
        return 200, envelope(f"<tds:GetServicesResponse>{items}</tds:GetServicesResponse>")
    if op == "GetProfiles":
        items = ""
        for tok, role, _p, w, hh, kbps in cam.streams:
            items += (
                f'<trt:Profiles token="{tok}" fixed="true"><tt:Name>{role}Stream</tt:Name>'
                '<tt:VideoSourceConfiguration token="VideoSourceToken"><tt:Name>VideoSourceConfig</tt:Name><tt:UseCount>2</tt:UseCount>'
                '<tt:SourceToken>VideoSource_1</tt:SourceToken><tt:Bounds x="0" y="0" width="1280" height="720"/></tt:VideoSourceConfiguration>'
                f'<tt:VideoEncoderConfiguration token="VideoEncoder_{tok}"><tt:Name>VideoEncoder_{role}</tt:Name><tt:UseCount>1</tt:UseCount>'
                f"<tt:Encoding>H264</tt:Encoding><tt:Resolution><tt:Width>{w}</tt:Width><tt:Height>{hh}</tt:Height></tt:Resolution>"
                "<tt:Quality>3</tt:Quality><tt:RateControl><tt:FrameRateLimit>25</tt:FrameRateLimit><tt:EncodingInterval>1</tt:EncodingInterval>"
                f"<tt:BitrateLimit>{kbps}</tt:BitrateLimit></tt:RateControl><tt:H264><tt:GovLength>50</tt:GovLength><tt:H264Profile>Main</tt:H264Profile></tt:H264>"
                '<tt:Multicast><tt:Address><tt:Type>IPv4</tt:Type><tt:IPv4Address>0.0.0.0</tt:IPv4Address></tt:Address><tt:Port>0</tt:Port>'
                "<tt:TTL>1</tt:TTL><tt:AutoStart>false</tt:AutoStart></tt:Multicast><tt:SessionTimeout>PT60S</tt:SessionTimeout>"
                "</tt:VideoEncoderConfiguration></trt:Profiles>")
        return 200, envelope(f"<trt:GetProfilesResponse>{items}</trt:GetProfilesResponse>")
    if op in ("GetStreamUri", "GetSnapshotUri"):
        tok = text_local(op_el, "ProfileToken")
        st = next((s for s in cam.streams if s[0] == tok), None)
        if st is None:
            return 400, fault("Sender", "ter:InvalidArgVal", "No such profile")
        if op == "GetStreamUri":
            uri, tag = f"rtsp://{h.xhost()}:{cam.rtsp_port}{st[2]}", "GetStreamUriResponse"
        else:
            uri, tag = f"{base}/onvif/snapshot?token={tok}", "GetSnapshotUriResponse"
        return 200, envelope(f"<trt:{tag}><trt:MediaUri><tt:Uri>{uri}</tt:Uri><tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>"
                             f"<tt:InvalidAfterReboot>false</tt:InvalidAfterReboot><tt:Timeout>PT60S</tt:Timeout></trt:MediaUri></trt:{tag}>")
    if not cam.events_service:
        return 400, fault("Receiver", "ter:ActionNotSupported", f"{op} not supported")
    if op == "GetEventProperties":
        return 200, envelope(
            "<tev:GetEventPropertiesResponse><tev:TopicNamespaceLocation>http://www.onvif.org/onvif/ver10/topics/topicns.xml"
            "</tev:TopicNamespaceLocation><wsnt:FixedTopicSet>true</wsnt:FixedTopicSet><wstop:TopicSet "
            'xmlns:wstop="http://docs.oasis-open.org/wsn/t-1"><tns1:RuleEngine><CellMotionDetector><Motion wstop:topic="true"/>'
            '</CellMotionDetector></tns1:RuleEngine><tns1:VideoSource><MotionAlarm wstop:topic="true"/></tns1:VideoSource></wstop:TopicSet>'
            "<wsnt:TopicExpressionDialect>http://www.onvif.org/ver10/tev/topicExpression/ConcreteSet</wsnt:TopicExpressionDialect>"
            "<tev:MessageContentFilterDialect>http://www.onvif.org/ver10/tev/messageContentFilter/ItemFilter</tev:MessageContentFilterDialect>"
            "<tev:MessageContentSchemaLocation>http://www.onvif.org/onvif/ver10/schema/onvif.xsd</tev:MessageContentSchemaLocation>"
            "</tev:GetEventPropertiesResponse>")
    if op == "CreatePullPointSubscription":
        secs = parse_duration(text_local(op_el, "InitialTerminationTime"), 60.0)
        with cam.cond:
            now = time.time()
            for k in [k for k, v in cam.subs.items() if v["until"] < now]:
                del cam.subs[k]
            if len(cam.subs) >= MAX_PULLPOINTS:
                return 400, fault("Receiver", "ter:Action", "Too many pull points")
            sid = secrets.token_hex(6)
            cam.subs[sid] = {"cursor": cam.seq, "until": now + secs, "init": True}
        return 200, envelope(
            f"<tev:CreatePullPointSubscriptionResponse><tev:SubscriptionReference><wsa:Address>{base}/onvif/subscription/{sid}"
            f"</wsa:Address></tev:SubscriptionReference><wsnt:CurrentTime>{iso(cam.now())}</wsnt:CurrentTime>"
            f"<wsnt:TerminationTime>{iso(cam.now() + secs)}</wsnt:TerminationTime></tev:CreatePullPointSubscriptionResponse>",
            "http://www.onvif.org/ver10/events/wsdl/EventPortType/CreatePullPointSubscriptionResponse")
    if op in ("PullMessages", "Renew", "Unsubscribe"):
        m = re.fullmatch(r"/onvif/subscription/(\w+)", path)
        sid = m.group(1) if m else ""
        with cam.cond:
            sub = cam.subs.get(sid)
            if sub is not None and sub["until"] < time.time():
                del cam.subs[sid]
                sub = None
            if sub is None:
                return 400, fault("Sender", "wsrf-rw:ResourceUnknownFault", "Unknown or expired subscription")
            if op == "Unsubscribe":
                del cam.subs[sid]
                return 200, envelope("<wsnt:UnsubscribeResponse/>", "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/UnsubscribeResponse")
            if op == "Renew":
                secs = parse_duration(text_local(op_el, "TerminationTime"), 60.0)
                sub["until"] = time.time() + secs
                return 200, envelope(f"<wsnt:RenewResponse><wsnt:TerminationTime>{iso(cam.now() + secs)}</wsnt:TerminationTime>"
                                     f"<wsnt:CurrentTime>{iso(cam.now())}</wsnt:CurrentTime></wsnt:RenewResponse>",
                                     "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/RenewResponse")
            # PullMessages: long poll until an event, the timeout, a drop or the message limit
            timeout = min(parse_duration(text_local(op_el, "Timeout"), 10.0), 300.0)
            limit = int(text_local(op_el, "MessageLimit", "10") or 10)
            gen, deadline = cam.gen, time.time() + timeout
            msgs = []
            if sub["init"]:
                sub["init"] = False
                msgs.append(("Initialized", cam.state["vmd"], time.time()))
            while not msgs:
                new = [e for e in cam.log if e[0] > sub["cursor"] and e[1] == "vmd"]
                sub["cursor"] = cam.seq
                msgs = [("Changed", on, t) for _s, _k, on, t in new]
                left = deadline - time.time()
                if msgs or left <= 0 or cam.gen != gen:
                    break
                cam.cond.wait(left)
            if cam.gen != gen:
                return None, None  # drop: reset the connection
            if len(msgs) > limit:  # keep the rest for the next pull
                msgs = msgs[:limit]
            term = sub["until"]
        alarm = "motionalarm" in cam.quirks
        items = ""
        for opn, on, t in msgs:
            if alarm:
                topic, src, data = ("tns1:VideoSource/MotionAlarm", '<tt:SimpleItem Name="Source" Value="VideoSource_1"/>',
                                    f'<tt:SimpleItem Name="State" Value="{str(on).lower()}"/>')
            else:
                topic = "tns1:RuleEngine/CellMotionDetector/Motion"
                src = ('<tt:SimpleItem Name="VideoSourceConfigurationToken" Value="VideoSourceToken"/>'
                       '<tt:SimpleItem Name="VideoAnalyticsConfigurationToken" Value="VideoAnalyticsToken"/>'
                       '<tt:SimpleItem Name="Rule" Value="MyMotionDetectorRule"/>')
                data = f'<tt:SimpleItem Name="IsMotion" Value="{str(on).lower()}"/>'
            items += (f'<wsnt:NotificationMessage><wsnt:Topic Dialect="http://www.onvif.org/ver10/tev/topicExpression/ConcreteSet">{topic}'
                      f'</wsnt:Topic><wsnt:Message><tt:Message UtcTime="{iso(t + cam.clock)}" PropertyOperation="{opn}">'
                      f"<tt:Source>{src}</tt:Source><tt:Data>{data}</tt:Data></tt:Message></wsnt:Message></wsnt:NotificationMessage>")
        return 200, envelope(f"<tev:PullMessagesResponse><tev:CurrentTime>{iso(cam.now())}</tev:CurrentTime>"
                             f"<tev:TerminationTime>{iso(term + cam.clock)}</tev:TerminationTime>{items}</tev:PullMessagesResponse>",
                             "http://www.onvif.org/ver10/events/wsdl/PullPointSubscription/PullMessagesResponse")
    return 400, fault("Receiver", "ter:ActionNotSupported", f"{op} not supported")


# ---------------------------------------------------------------- Foscam CGI

def foscam_answer(cam, qs):
    def res(code, fields=()):
        inner = "".join(f"\n    <{k}>{v}</{k}>" for k, v in fields)
        return f"<CGI_Result>\n    <result>{code}</result>{inner}\n</CGI_Result>\n"

    cmd, usr, pwd = qs.get("cmd", [""])[0], qs.get("usr", [None])[0], qs.get("pwd", [None])[0]
    if usr is None or pwd is None:
        return res(-1)
    if usr != USER or not hmac.compare_digest(pwd, cam.password()):
        return res(-2)
    off = "motionoff" in cam.quirks
    if cmd == "getDevState":
        alarm = 0 if off else (2 if cam.state["vmd"] else 1)
        return res(0, [("IOAlarm", 0), ("motionDetectAlarm", alarm), ("soundAlarm", 0), ("record", 0), ("sdState", 0),
                       ("sdFreeSpace", "0k"), ("sdTotalSpace", "0k"), ("ntpState", 1), ("ddnsState", 0), ("url", ""),
                       ("upnpState", 0), ("isWifiConnected", 1), ("wifiConnectedAP", "bench"), ("infraLedState", 0)])
    if cmd == "getDevInfo":
        t = time.localtime(cam.now())
        return res(0, [("productName", cam.model), ("serialNo", f"BENCH{cam.index:04d}"), ("devName", urllib.parse.quote(cam.device_name)),
                       ("mac", f"02FACECA00{cam.index:02X}"), ("year", t.tm_year), ("mon", t.tm_mon), ("day", t.tm_mday),
                       ("hour", t.tm_hour), ("min", t.tm_min), ("sec", t.tm_sec), ("timeZone", -3600),
                       ("firmwareVer", cam.firmware), ("hardwareVer", "1.4.1.10")])
    if cmd == "getProductModelName":
        return res(0, [("modelName", cam.model)])
    if cmd == "getPortInfo":
        if "rtsphttp" in cam.quirks:  # FI98xx: RTSP on the web port, no rtspPort field
            return res(0, [("webPort", cam.port), ("mediaPort", cam.port), ("httpsPort", 0), ("onvifPort", cam.port)])
        return res(0, [("webPort", cam.port), ("mediaPort", cam.rtsp_port), ("httpsPort", 0), ("onvifPort", cam.port),
                       ("rtspPort", cam.rtsp_port)])
    if cmd == "getMotionDetectConfig":
        sched = [(f"schedule{i}", 281474976710655) for i in range(7)]
        area = [(f"area{i}", 1023) for i in range(10)]
        return res(0, [("isEnable", 0 if off else 1), ("linkage", 0), ("snapInterval", 1), ("sensitivity", 1),
                       ("triggerInterval", 5)] + sched + area)
    if cmd == "snapPicture2":
        return None  # the caller sends a JPEG
    if cmd == "rebootSystem":
        cam.reboot()
        return res(0)
    return res(-3)


# ---------------------------------------------------------------- ISAPI

def isapi_ns(cam):
    v = "ver10" if "ns10" in cam.quirks else "ver20"
    return f'version="2.0" xmlns="http://www.hikvision.com/{v}/XMLSchema"'


def isapi_alert(cam, h, etype, state, count, desc):
    t = time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(cam.now()))
    return (f'<EventNotificationAlert {isapi_ns(cam)}>\n<ipAddress>{h.xhost()}</ipAddress>\n<portNo>{cam.port}</portNo>\n'
            f"<protocol>HTTP</protocol>\n<macAddress>02:fa:ce:ca:00:{cam.index:02x}</macAddress>\n<channelID>1</channelID>\n"
            f"<dateTime>{t}+01:00</dateTime>\n<activePostCount>{count}</activePostCount>\n<eventType>{etype}</eventType>\n"
            f"<eventState>{state}</eventState>\n<eventDescription>{desc}</eventDescription>\n</EventNotificationAlert>\n")


def isapi_doc(cam, h, path):
    ns = isapi_ns(cam)
    if path == "/ISAPI/System/deviceInfo":
        return (f'<?xml version="1.0" encoding="UTF-8"?>\n<DeviceInfo {ns}>\n<deviceName>{cam.device_name}</deviceName>\n'
                f"<deviceID>{cam.uuid}</deviceID>\n<model>{cam.model}</model>\n<serialNumber>{cam.model}BENCH{cam.index:04d}</serialNumber>\n"
                f"<macAddress>02:fa:ce:ca:00:{cam.index:02x}</macAddress>\n<firmwareVersion>{cam.firmware.split()[0]}</firmwareVersion>\n"
                f"<firmwareReleasedDate>{cam.firmware.split()[-1]}</firmwareReleasedDate>\n<deviceType>IPCamera</deviceType>\n</DeviceInfo>\n")
    if path in ("/ISAPI/Streaming/channels", "/ISAPI/Streaming/channels/"):
        items = ""
        for _tok, role, p, w, hh, kbps in cam.streams:
            cid = p.rsplit("/", 1)[-1]
            items += (f"<StreamingChannel {ns}>\n<id>{cid}</id>\n<channelName>{cam.name}</channelName>\n<enabled>true</enabled>\n"
                      f"<Transport><rtspPortNo>{cam.rtsp_port}</rtspPortNo><ControlProtocolList><ControlProtocol><streamingTransport>RTSP"
                      "</streamingTransport></ControlProtocol></ControlProtocolList></Transport>\n"
                      f"<Video><enabled>true</enabled><videoInputChannelID>1</videoInputChannelID><videoCodecType>H.264</videoCodecType>"
                      f"<videoResolutionWidth>{w}</videoResolutionWidth><videoResolutionHeight>{hh}</videoResolutionHeight>"
                      f"<videoQualityControlType>CBR</videoQualityControlType><constantBitRate>{kbps}</constantBitRate>"
                      "<maxFrameRate>2500</maxFrameRate><GovLength>50</GovLength></Video>\n</StreamingChannel>\n")
        return f'<?xml version="1.0" encoding="UTF-8"?>\n<StreamingChannelList {ns}>\n{items}</StreamingChannelList>\n'
    if path == "/ISAPI/Security/adminAccesses":
        items = "".join(f"<AdminAccessProtocol>\n<id>{i}</id>\n<enabled>true</enabled>\n<protocol>{proto}</protocol>\n<portNo>{port}</portNo>\n"
                        "</AdminAccessProtocol>\n" for i, (proto, port) in enumerate((("HTTP", cam.port), ("HTTPS", 443), ("DEV_MANAGE", 8000),
                                                                                       ("RTSP", cam.rtsp_port)), 1))
        return f'<?xml version="1.0" encoding="UTF-8"?>\n<AdminAccessProtocolList {ns}>\n{items}</AdminAccessProtocolList>\n'
    if path == "/ISAPI/Event/triggers":
        center = "" if "nocenter" in cam.quirks else \
            "<EventTriggerNotification><id>center</id><notificationMethod>center</notificationMethod></EventTriggerNotification>"
        items = "".join(f"<EventTrigger><id>{t}-1</id><eventType>{t}</eventType><videoInputChannelID>1</videoInputChannelID>"
                        f"<EventTriggerNotificationList>{center}</EventTriggerNotificationList></EventTrigger>\n" for t in ("VMD", "PIR"))
        return f'<?xml version="1.0" encoding="UTF-8"?>\n<EventTriggerList {ns}>\n{items}</EventTriggerList>\n'
    return None


# ---------------------------------------------------------------- snapshots

_snap_lock, _snap_cache = threading.Lock(), {}


def snapshot(cam):
    """A JPEG with the camera's name and clock (ffmpeg), cached 1 s; a tiny fixed JPEG otherwise."""
    if not shutil.which("ffmpeg") or os.environ.get("FAKECAM_NO_FFMPEG"):
        return TINY_JPEG
    with _snap_lock:
        hit = _snap_cache.get(cam.name)
        if hit and time.time() - hit[0] < 1:
            return hit[1]
        with tempfile.TemporaryDirectory() as d:
            txt = os.path.join(d, "t.txt")
            with open(txt, "w") as f:
                f.write(f"{cam.name}  {time.strftime('%Y-%m-%d %H:%M:%S', time.localtime(cam.now()))}")
            try:
                out = subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "testsrc2=s=640x360:d=1", "-frames:v", "1",
                                      "-vf", f"drawtext=textfile={txt}:fontsize=28:fontcolor=white:box=1:boxcolor=black@0.6:x=10:y=10",
                                      "-f", "image2pipe", "-c:v", "mjpeg", "-"], capture_output=True, timeout=5).stdout
            except (OSError, subprocess.TimeoutExpired):
                out = b""
        jpg = out if out[:2] == b"\xff\xd8" else TINY_JPEG
        _snap_cache[cam.name] = (time.time(), jpg)
        return jpg


# ---------------------------------------------------------------- HTTP

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    cam = None  # set per server

    def handle(self):
        if self.cam.kind == "foscam" and self.rtsp_on_http():
            return
        super().handle()

    def rtsp_on_http(self):
        """The FI98xx serve RTSP on their web port: a connection whose first line is an RTSP
        request is passed, both ways, to the relay on the camera's RTSP port."""
        try:
            head = self.connection.recv(1024, socket.MSG_PEEK)
        except OSError:
            return False
        if not head.split(b"\r\n", 1)[0].rstrip().endswith(b"RTSP/1.0"):
            return False
        if self.cam.down() or "rtspdead" in self.cam.quirks:
            return True  # closed without an answer: RTSP refuses until a restart
        host = self.server.server_address[0]
        host = "127.0.0.1" if host in ("0.0.0.0", "") else host
        try:
            up = socket.create_connection((host, self.cam.rtsp_port), timeout=5)
        except OSError:
            return True  # nothing behind: the connection closes, as a camera without RTSP would
        up.settimeout(None)
        with self.cam.cond:
            self.cam.relays.add(up)

        def pump(src, dst):
            try:
                while True:
                    data = src.recv(65536)
                    if not data:
                        break
                    dst.sendall(data)
            except OSError:
                pass
            for x in (src, dst):
                try:
                    x.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

        t = threading.Thread(target=pump, args=(up, self.connection), daemon=True)
        t.start()
        pump(self.connection, up)
        t.join()
        with self.cam.cond:
            self.cam.relays.discard(up)
        up.close()
        return True

    def log_message(self, fmt, *args):
        if os.environ.get("FAKECAM_VERBOSE"):
            sys.stderr.write(f"[{self.cam.name}] {fmt % args}\n")

    def version_string(self):
        return {"foscam": "lighttpd/1.4.31", "abus": "webserver", "onvif": "gSOAP/2.8"}[self.cam.kind]

    def date_time_string(self, timestamp=None):  # the camera's (maybe wrong) clock
        return super().date_time_string(self.cam.now() if timestamp is None else timestamp)

    def xhost(self):
        if "wronghost" in self.cam.quirks:
            return NAT_HOST
        host = self.headers.get("Host", "127.0.0.1")
        return host.rsplit(":", 1)[0] if not host.endswith("]") else host

    def send(self, code, body, ctype="text/plain", headers=()):
        data = b(body)
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def reset(self):
        """Close with RST, no answer."""
        try:
            self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        except OSError:
            pass
        self.close_connection = True

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def do_HEAD(self):
        self.route()

    def do_GET(self):
        self.route()

    def do_POST(self):
        self.route()

    def do_PUT(self):
        self.route()

    def route(self):
        cam = self.cam
        u = urllib.parse.urlsplit(self.path)
        path, qs = u.path, urllib.parse.parse_qs(u.query, keep_blank_values=True)
        if path == "/_ctl" or path.startswith("/_ctl/"):
            self.body()
            return self.ctl(path, qs)
        with cam.cond:
            cam.requests += 1
            mode, delay = cam.fault, cam.delay
        if mode == "reset" or cam.down():
            return self.reset()
        if mode == "slow":
            time.sleep(delay)
        payload = self.body()
        if cam.kind == "foscam" and path == "/cgi-bin/CGIProxy.fcgi":
            out = foscam_answer(cam, qs)
            if out is None:
                return self.send(200, snapshot(cam), "image/jpeg")
            return self.send(200, out, "text/plain")
        if path.startswith("/onvif/"):
            if path == "/onvif/snapshot":
                if not self.http_auth():
                    return
                return self.send(200, snapshot(cam), "image/jpeg")
            if self.command != "POST":
                return self.send(405, "POST only\n")
            try:
                root = ET.fromstring(payload)
            except ET.ParseError:
                return self.send(400, fault("Sender", "ter:WellFormed", "Not XML"), "application/soap+xml; charset=utf-8")
            code, xml = onvif_answer(cam, self, root, path)
            if code is None:
                return self.reset()
            return self.send(code, xml, "application/soap+xml; charset=utf-8")
        if cam.kind == "abus" and path.startswith("/ISAPI/"):
            if not self.http_auth(basic=True):
                return
            if path == "/ISAPI/Event/notification/alertStream":
                return self.alert_stream()
            if path == "/ISAPI/System/reboot":
                if self.command != "PUT":
                    return self.send(405, "PUT only\n")
                cam.reboot()
                return self.send(200, f'<?xml version="1.0" encoding="UTF-8"?>\n<ResponseStatus {isapi_ns(cam)}><requestURL>/ISAPI/System/reboot</requestURL>'
                                      "<statusCode>1</statusCode><statusString>OK</statusString><subStatusCode>ok</subStatusCode></ResponseStatus>\n",
                                 "application/xml")
            if re.fullmatch(r"/ISAPI/Streaming/channels/\d+/picture", path, re.I):
                return self.send(200, snapshot(cam), "image/jpeg")
            doc = isapi_doc(cam, self, path)
            if doc is None:
                return self.send(404, f'<?xml version="1.0" encoding="UTF-8"?>\n<ResponseStatus {isapi_ns(cam)}><statusCode>4</statusCode>'
                                      "<statusString>Invalid Operation</statusString><subStatusCode>notSupport</subStatusCode></ResponseStatus>\n",
                                 "application/xml")
            return self.send(200, doc, "application/xml")
        if cam.kind == "abus" and path in ("/", "/doc/page/login.asp"):
            return self.send(200, "<html><body>login</body></html>\n", "text/html")
        return self.send(404, "not found\n")

    def http_auth(self, basic=False):
        cam, auth = self.cam, self.headers.get("Authorization", "")
        if check_digest(cam.nonces, self.command, auth, cam.realm, cam.password()) or (basic and check_basic(auth, cam.password())):
            return True
        stale = ""
        if auth.lower().startswith("digest "):
            p = parse_auth_params(auth[7:])
            if p.get("username") == USER and not cam.nonces.valid(p.get("nonce", "")):
                stale = ', stale="true"'
        hdrs = [("WWW-Authenticate", f'Digest qop="auth", realm="{cam.realm}", nonce="{cam.nonces.new()}"{stale}')]
        if basic:
            hdrs.append(("WWW-Authenticate", f'Basic realm="{cam.realm}"'))
        self.send(401, '<?xml version="1.0" encoding="UTF-8"?>\n<userCheck>\n<statusValue>401</statusValue>\n'
                       "<statusString>Unauthorized</statusString>\n</userCheck>\n", "application/xml", hdrs)
        return False

    def alert_stream(self):
        cam = self.cam
        bnd = "boundary"
        ctype = "multipart/x-mixed-replace" if "xmixed" in cam.quirks else "multipart/mixed"
        self.send_response(200)
        self.send_header("Content-Type", f"{ctype}; boundary={bnd}")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        with cam.cond:
            cursor, gen = cam.seq, cam.gen
            cam.streams_open += 1
        counts = {"vmd": 0, "pir": 0}
        last_pulse = {"vmd": 0.0, "pir": 0.0}
        last_hb = time.time()  # first heartbeat after one interval, as the camera does
        names = {"vmd": ("VMD", "Motion alarm"), "pir": ("PIR", "PIR alarm")}
        try:
            while True:
                with cam.cond:
                    now = time.time()
                    waits = [last_hb + cam.heartbeat - now]
                    waits += [last_pulse[k] + 1 - now for k in ("vmd", "pir") if cam.state[k]]
                    if cam.seq == cursor and cam.gen == gen:
                        cam.cond.wait(max(0.01, min(waits)))
                    new = [e for e in cam.log if e[0] > cursor]
                    cursor = cam.seq
                    if cam.gen != gen:
                        return self.reset()
                    active = {k: cam.state[k] for k in ("vmd", "pir")}
                    quirks = set(cam.quirks)
                    hb = cam.heartbeat
                if "stall" in quirks:
                    continue
                parts, now = [], time.time()
                for _s, k, on, _t in new:
                    if on:
                        counts[k] += 1
                        last_pulse[k] = now
                        parts.append(isapi_alert(cam, self, names[k][0], "active", counts[k], names[k][1]))
                    elif "noinactive" not in quirks:
                        parts.append(isapi_alert(cam, self, names[k][0], "inactive", 0, names[k][1]))
                        counts[k] = 0
                for k in ("vmd", "pir"):
                    if active[k] and now - last_pulse[k] >= 1:
                        counts[k] += 1
                        last_pulse[k] = now
                        parts.append(isapi_alert(cam, self, names[k][0], "active", counts[k], names[k][1]))
                if now - last_hb >= hb:
                    last_hb = now
                    parts.append(isapi_alert(cam, self, "videoloss", "inactive", 0, "videoloss alarm"))
                for p in parts:
                    data = b(p)
                    self.wfile.write(b(f"--{bnd}\r\nContent-Type: application/xml; charset=\"UTF-8\"\r\n"
                                       f"Content-Length: {len(data)}\r\n\r\n") + data + b"\r\n")
                if parts:
                    self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            return
        finally:
            with cam.cond:
                cam.streams_open -= 1

    def ctl(self, path, qs):
        def arg(k, d=None):
            return qs.get(k, [d])[0]

        parts = path.strip("/").split("/")
        if len(parts) == 1:
            return self.send(200, json.dumps([c.info() for c in CAMS.values()], indent=1), "application/json")
        cam = CAMS.get(parts[1])
        if cam is None:
            return self.send(404, json.dumps({"error": f"no camera {parts[1]}", "cameras": list(CAMS)}), "application/json")
        op = parts[2] if len(parts) > 2 else ""
        try:
            if op == "motion":
                kind = arg("kind", "vmd")
                if kind not in cam.state:
                    raise ValueError("kind is vmd or pir")
                secs = arg("secs")
                cam.set_motion(kind, arg("on", "1") not in ("0", "false", "off"), float(secs) if secs else None)
            elif op == "drop":
                cam.drop()
            elif op == "reboot":
                cam.drop(forget=True)
            elif op == "flood":
                kind, gap = arg("kind", "vmd"), float(arg("gap", "0.05"))
                if kind not in cam.state:
                    raise ValueError("kind is vmd or pir")
                for _ in range(int(arg("n", "20"))):
                    cam.emit(kind, True)
                    time.sleep(gap)
                    cam.emit(kind, False)
                    time.sleep(gap)
            elif op == "fault":
                mode = arg("mode", "none")
                if mode not in ("none", "wrongpass", "slow", "reset"):
                    raise ValueError("mode is none, wrongpass, slow or reset")
                cam.fault = mode
                if arg("delay"):
                    cam.delay = float(arg("delay"))
            elif op == "clock":
                cam.clock = float(arg("offset", "0"))
            elif op == "quirk":
                q = {x for x in (arg("set", "") or "").split(",") if x}
                if q - QUIRKS:
                    raise ValueError(f"unknown quirk {sorted(q - QUIRKS)}; known {sorted(QUIRKS)}")
                cam.quirks = q
                with cam.cond:
                    cam.cond.notify_all()
            elif op == "heartbeat":
                cam.heartbeat = max(0.1, float(arg("secs", "5")))
            elif op == "rebootsecs":
                cam.reboot_secs = max(0.0, float(arg("secs", "3")))
            elif op:
                raise ValueError(f"unknown control {op}")
        except ValueError as e:
            return self.send(400, json.dumps({"error": str(e)}), "application/json")
        return self.send(200, json.dumps(cam.info(), indent=1), "application/json")


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def start_cameras(kinds, base, bind, rtsp_port):
    servers = []
    count = collections.Counter()
    for i, kind in enumerate(kinds):
        if kind not in PROFILES:
            raise SystemExit(f"unknown camera kind {kind} (foscam, abus, onvif)")
        count[kind] += 1
        name = kind if count[kind] == 1 else f"{kind}{count[kind]}"
        h = type(f"H_{name}", (Handler,), {})
        srv = Server((bind, base + i if base else 0), h)
        cam = Cam(name, kind, i + 1, srv.server_address[1], rtsp_port, count[kind])
        h.cam = cam
        CAMS[name] = cam
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        servers.append(srv)
    return servers


# ---------------------------------------------------------------- WS-Discovery

def scopes_of(cam):
    """The ONVIF scopes (WS-Discovery and GetScopes), the device name percent-encoded; the
    Foscam's as measured on the real ones (research/cameras-and-events.md §1): no name scope, its
    name is only in getDevInfo."""
    name = urllib.parse.quote(cam.device_name)
    if cam.kind == "foscam":
        return ("onvif://www.onvif.org/type/video_encoder onvif://www.onvif.org/type/audio_encoder onvif://www.onvif.org/type/ptz "
                "onvif://www.onvif.org/hardware/IPC-model onvif://www.onvif.org/location/country/china")
    return (f"onvif://www.onvif.org/Profile/Streaming onvif://www.onvif.org/Profile/G onvif://www.onvif.org/hardware/{cam.model} "
            f"onvif://www.onvif.org/name/{name} onvif://www.onvif.org/location/city/bench")


def wsd_match(cam, relates, host):
    xaddr = f"http://{NAT_HOST if 'wronghost' in cam.quirks else host}:{cam.port}/onvif/device_service"
    types = "tdn:NetworkVideoTransmitter" if cam.kind == "foscam" else "dn:NetworkVideoTransmitter tds:Device"
    scopes = scopes_of(cam)
    return ('<?xml version="1.0" encoding="UTF-8"?>\n<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" '
            'xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" '
            'xmlns:dn="http://www.onvif.org/ver10/network/wsdl" xmlns:tdn="http://www.onvif.org/ver10/network/wsdl" '
            'xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><s:Header>'
            f"<a:MessageID>uuid:{uuid.uuid4()}</a:MessageID><a:RelatesTo>{relates}</a:RelatesTo>"
            "<a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To>"
            "<a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action></s:Header><s:Body><d:ProbeMatches>"
            f"<d:ProbeMatch><a:EndpointReference><a:Address>urn:uuid:{cam.uuid}</a:Address></a:EndpointReference>"
            f"<d:Types>{types}</d:Types><d:Scopes>{scopes}</d:Scopes><d:XAddrs>{xaddr}</d:XAddrs>"
            "<d:MetadataVersion>1</d:MetadataVersion></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>")


def start_wsd(bind, port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind((bind, port))

    def loop():
        while True:
            data, peer = sock.recvfrom(65535)
            try:
                root = ET.fromstring(data)
            except ET.ParseError:
                continue
            if find_local(root, "Probe") is None:
                continue
            types = text_local(root, "Types")
            if types and not any(t in types for t in ("NetworkVideoTransmitter", "Device")):
                continue
            relates = text_local(root, "MessageID")
            for cam in CAMS.values():
                sock.sendto(b(wsd_match(cam, relates, bind)), peer)

    threading.Thread(target=loop, daemon=True).start()
    return sock


def start_wsd_multicast(host, port):
    """WS-Discovery on the multicast group (discovery quirk for tests): joins 239.255.255.250
    on the default card and answers Probes sent to the group on `port` like start_wsd (real
    cameras listen on 3702; tests use another port so they never clash with a NAS's wsdd)."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("", port))
    sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, socket.inet_aton("239.255.255.250") + socket.inet_aton("0.0.0.0"))

    def loop():
        while True:
            data, peer = sock.recvfrom(65535)
            try:
                root = ET.fromstring(data)
            except ET.ParseError:
                continue
            if find_local(root, "Probe") is None:
                continue
            relates = text_local(root, "MessageID")
            for cam in CAMS.values():
                sock.sendto(b(wsd_match(cam, relates, host)), peer)

    threading.Thread(target=loop, daemon=True).start()
    return sock


# ---------------------------------------------------------------- RTSP relay

ALIASES = {
    "main": ("/main", "/videomain", "/streaming/channels/101", "/stream1", "/live/main"),
    "sub": ("/sub", "/videosub", "/streaming/channels/102", "/stream2", "/live/sub"),
    "main265": ("/h265/main", "/main265", "/streaming/channels/201"),
}


class Stream:
    """RTP from ffmpeg on a UDP port, fanned out to RTSP clients; GOP cache for a quick start."""

    def __init__(self, name, udp_port, sdp_file, bind):
        self.name, self.sdp_file = name, sdp_file
        self.lock, self.clients, self.gop = threading.Lock(), [], []
        self.codec = None
        self.rtp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.rtp.bind((bind, udp_port))
        self.rtcp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.rtcp.bind((bind, udp_port + 1))
        threading.Thread(target=self.pump, args=(self.rtp, 0), daemon=True).start()
        threading.Thread(target=self.pump, args=(self.rtcp, 1), daemon=True).start()

    def sdp(self):
        try:
            with open(self.sdp_file) as f:
                raw = f.read()
        except OSError:
            return None
        out = ["v=0", "o=- 0 0 IN IP4 0.0.0.0", f"s=fakecam {self.name}", "c=IN IP4 0.0.0.0", "t=0 0", "a=control:*"]
        media = False
        for line in raw.splitlines():
            if line.startswith("m="):
                media = True
                out.append(re.sub(r"^m=(\w+) \d+", r"m=\1 0", line))
            elif media and line.startswith("a=") and not line.startswith("a=control"):
                out.append(line)
                m = re.match(r"a=rtpmap:\d+ (\w+)/", line)
                if m:
                    self.codec = m.group(1).upper()
        if not media:
            return None
        out.append("a=control:trackID=0")
        return "\r\n".join(out) + "\r\n"

    def keyframe_start(self, pkt):
        if len(pkt) < 13:
            return False
        off = 12 + 4 * (pkt[0] & 0x0F)
        if pkt[0] & 0x10 and len(pkt) >= off + 4:
            off += 4 + 4 * struct.unpack("!H", pkt[off + 2:off + 4])[0]
        if off >= len(pkt):
            return False
        if self.codec == "H265":
            t = (pkt[off] >> 1) & 0x3F
            if t == 48 and len(pkt) > off + 4:            # aggregation packet: its first unit
                t = (pkt[off + 4] >> 1) & 0x3F
            return t == 32                                # VPS (repeated before every IDR)
        t = pkt[off] & 0x1F
        if t == 24 and len(pkt) > off + 3:                # STAP-A: its first unit
            t = pkt[off + 3] & 0x1F
        return t == 7                                     # SPS (ffmpeg repeats it before every IDR)

    def pump(self, sock, channel):
        while True:
            pkt, _ = sock.recvfrom(65535)
            frame = b"$" + bytes([channel]) + struct.pack("!H", len(pkt)) + pkt
            with self.lock:
                if channel == 0:
                    if self.codec is None:
                        self.sdp()
                    if self.keyframe_start(pkt) or len(self.gop) >= 4000:
                        self.gop = []
                    self.gop.append(frame)
                clients = list(self.clients)
            for c in clients:
                c.send_media(frame)

    def attach(self, client):
        with self.lock:
            first = list(self.gop)
            self.clients.append(client)
        return first

    def detach(self, client):
        with self.lock:
            if client in self.clients:
                self.clients.remove(client)


class RtspClient:
    def __init__(self, sock, relay):
        self.sock, self.relay = sock, relay
        self.wlock = threading.Lock()
        self.stream, self.session, self.playing, self.dead = None, None, False, False
        self.channel = 0

    def write(self, data):
        try:
            with self.wlock:
                self.sock.sendall(data)
        except OSError:
            self.dead = True

    def send_media(self, frame):
        if self.playing and not self.dead:
            if self.channel:
                frame = frame[:1] + bytes([frame[1] + self.channel]) + frame[2:]
            self.write(frame)

    def reply(self, code, reason, cseq, headers=(), body=""):
        lines = [f"RTSP/1.0 {code} {reason}", f"CSeq: {cseq}", "Server: fakecam-rtsp",
                 f"Date: {time.strftime('%a, %d %b %Y %H:%M:%S GMT', time.gmtime())}"]
        lines += [f"{k}: {v}" for k, v in headers]
        if body:
            lines.append(f"Content-Length: {len(b(body))}")
        self.write(b("\r\n".join(lines) + "\r\n\r\n" + body))

    def run(self):
        f = self.sock.makefile("rb")
        try:
            while not self.dead:
                first = f.read(1)
                if not first:
                    break
                if first == b"$":  # interleaved data from the client (RTCP receiver reports)
                    hdr = f.read(3)
                    if len(hdr) < 3:
                        break
                    f.read(struct.unpack("!H", hdr[1:])[0])
                    continue
                line = first + f.readline()
                if not line.strip():
                    continue
                headers = {}
                while True:
                    hl = f.readline()
                    if not hl or hl in (b"\r\n", b"\n"):
                        break
                    k, _, v = hl.decode(errors="replace").partition(":")
                    headers[k.strip().lower()] = v.strip()
                n = int(headers.get("content-length", "0") or 0)
                if n:
                    f.read(n)
                parts = line.decode(errors="replace").split()
                if len(parts) < 3:
                    break
                self.handle(parts[0].upper(), parts[1], headers)
        except OSError:
            pass
        finally:
            if self.stream:
                self.stream.detach(self)
            try:
                self.sock.close()
            except OSError:
                pass

    def handle(self, method, url, headers):
        cseq = headers.get("cseq", "0")
        relay = self.relay
        if method == "OPTIONS":
            return self.reply(200, "OK", cseq, [("Public", "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER, SET_PARAMETER")])
        if method in ("GET_PARAMETER", "SET_PARAMETER"):
            return self.reply(200, "OK", cseq, [("Session", self.session)] if self.session else [])
        if method == "TEARDOWN":
            self.reply(200, "OK", cseq)
            self.dead = True
            return None
        if not relay.anon:
            auth = headers.get("authorization", "")
            if not check_digest(relay.nonces, method, auth, relay.realm, PASSWORD):
                return self.reply(401, "Unauthorized", cseq, [("WWW-Authenticate", f'Digest realm="{relay.realm}", nonce="{relay.nonces.new()}"')])
        path = urllib.parse.urlsplit(url).path
        path = re.sub(r"/trackID=\d+$", "", path).rstrip("/").lower() or "/"
        name = next((k for k, v in ALIASES.items() if path in v), None)
        stream = relay.streams.get(name)
        if method == "DESCRIBE":
            sdp = stream.sdp() if stream else None
            if sdp is None:
                return self.reply(404, "Stream Not Found", cseq)
            base = url.rstrip("/") + "/"
            return self.reply(200, "OK", cseq, [("Content-Base", base), ("Content-Type", "application/sdp")], sdp)
        if method == "SETUP":
            if stream is None:
                return self.reply(404, "Stream Not Found", cseq)
            tr = headers.get("transport", "")
            if "TCP" not in tr.upper():
                return self.reply(461, "Unsupported Transport", cseq)
            m = re.search(r"interleaved=(\d+)", tr)
            self.channel = int(m.group(1)) if m else 0
            self.stream, self.session = stream, self.session or secrets.token_hex(8)
            return self.reply(200, "OK", cseq, [("Transport", f"RTP/AVP/TCP;unicast;interleaved={self.channel}-{self.channel + 1}"),
                                                ("Session", f"{self.session};timeout=60")])
        if method == "PLAY":
            if self.stream is None:
                return self.reply(455, "Method Not Valid in This State", cseq)
            with self.wlock:  # the reply goes out before the first packet
                first = self.stream.attach(self)
                hdrs = [("Session", self.session), ("Range", "npt=0.000-")]
                if first:
                    seq, ts = struct.unpack("!HI", first[0][6:12])
                    hdrs.append(("RTP-Info", f"url={url.rstrip('/')}/trackID=0;seq={seq};rtptime={ts}"))
                lines = ["RTSP/1.0 200 OK", f"CSeq: {cseq}", "Server: fakecam-rtsp"] + [f"{k}: {v}" for k, v in hdrs]
                try:
                    self.sock.sendall(b("\r\n".join(lines) + "\r\n\r\n"))
                    self.playing = True
                    for fr in first:
                        if self.channel:
                            fr = fr[:1] + bytes([fr[1] + self.channel]) + fr[2:]
                        self.sock.sendall(fr)
                except OSError:
                    self.dead = True
            return None
        return self.reply(501, "Not Implemented", cseq)


class Relay:
    def __init__(self, bind, port, streams, anon=False):
        self.anon, self.realm, self.nonces = anon, "fakecam", Nonces()
        self.streams = {}
        for spec in streams:
            name, _, rest = spec.partition("=")
            udp, _, sdp = rest.partition(":")
            self.streams[name] = Stream(name, int(udp), sdp, bind)
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind((bind, port))
        self.sock.listen(16)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            s, _ = self.sock.accept()
            s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            s.settimeout(None)
            # a client that stops reading (stalled, gone without a FIN) must not block the
            # fan-out to the others: its sends fail after 5 s and it is dropped
            s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDTIMEO, struct.pack("ll", 5, 0))
            threading.Thread(target=RtspClient(s, self).run, daemon=True).start()


# ---------------------------------------------------------------- self-test

def selftest():
    results = []

    def check(name, cond, detail=""):
        results.append(cond)
        print(f"{'PASS' if cond else 'FAIL'}  {name}{'' if cond else '  ' + str(detail)[:300]}", flush=True)

    os.environ["FAKECAM_NO_FFMPEG"] = "1"  # snapshots: the fixed JPEG, quick
    start_cameras(["foscam", "abus", "onvif"], 0, "127.0.0.1", 18554)
    fos, abus, onv = CAMS["foscam"], CAMS["abus"], CAMS["onvif"]
    for c in CAMS.values():
        c.heartbeat = 0.5

    def url(cam, path):
        return f"http://127.0.0.1:{cam.port}{path}"

    def get(u, data=None, timeout=10, opener=None):
        req = urllib.request.Request(u, data=data, method="POST" if data is not None else "GET")
        try:
            r = (opener or urllib.request.build_opener()).open(req, timeout=timeout)
            return r.status, r.read(), r.headers
        except urllib.error.HTTPError as e:
            return e.code, e.read(), e.headers

    def ctl(cam, op, **kw):
        return get(url(cam, f"/_ctl/{cam.name}/{op}?{urllib.parse.urlencode(kw)}"), data=b"")

    def digest_opener(cam, pw=PASSWORD):
        pm = urllib.request.HTTPPasswordMgrWithDefaultRealm()
        pm.add_password(None, url(cam, "/"), USER, pw)
        return urllib.request.build_opener(urllib.request.HTTPDigestAuthHandler(pm))

    def cgi(cmd, usr=USER, pwd=PASSWORD):
        q = {"cmd": cmd}
        if usr is not None:
            q.update(usr=usr, pwd=pwd)
        return get(url(fos, "/cgi-bin/CGIProxy.fcgi?" + urllib.parse.urlencode(q)))

    def result(body):
        m = re.search(rb"<result>(-?\d+)</result>", body)
        return int(m.group(1)) if m else None

    # Foscam
    check("foscam: no credentials -> -1", result(cgi("getDevState", None)[1]) == -1)
    check("foscam: bad password -> -2", result(cgi("getDevState", pwd="nope")[1]) == -2)
    st, body, _ = cgi("getDevState")
    check("foscam: getDevState idle motionDetectAlarm=1", b"<motionDetectAlarm>1</motionDetectAlarm>" in body, body)
    ctl(fos, "motion", on=1)
    check("foscam: motion on -> motionDetectAlarm=2", b"<motionDetectAlarm>2</motionDetectAlarm>" in cgi("getDevState")[1])
    ctl(fos, "motion", on=0)
    for cmd, needle in (("getDevInfo", b"<devName>Front%20door</devName>"), ("getProductModelName", b"<modelName>"),
                        ("getPortInfo", b"<mediaPort>18554</mediaPort>"), ("getMotionDetectConfig", b"<isEnable>1</isEnable>")):
        body = cgi(cmd)[1]
        check(f"foscam: {cmd}", result(body) == 0 and needle in body, body)
    st, body, hd = cgi("snapPicture2")
    check("foscam: snapPicture2 JPEG", body[:2] == b"\xff\xd8" and hd.get("Content-Type") == "image/jpeg")
    check("foscam: unknown cmd -> -3", result(cgi("noSuchCommand")[1]) == -3)
    ctl(fos, "rebootsecs", secs=0.3)
    ctl(fos, "quirk", set="rtsphttp,rtspdead")
    check("foscam: rebootSystem -> 0, counted, rtspdead cleared",
          result(cgi("rebootSystem")[1]) == 0 and fos.info()["reboots"] == 1 and "rtspdead" not in fos.quirks)
    check("foscam: down right after the restart", fos.down())
    time.sleep(0.4)
    check("foscam: back after rebootsecs", not fos.down() and result(cgi("getDevInfo")[1]) == 0)
    ctl(fos, "rebootsecs", secs=3)
    ctl(fos, "quirk", set="rtsphttp")
    body = cgi("getPortInfo")[1]
    check("foscam: quirk rtsphttp -> mediaPort is the web port", f"<mediaPort>{fos.port}</mediaPort>".encode() in body and b"rtspPort" not in body, body)
    ctl(fos, "quirk", set="")
    # RTSP on the web port: passed to the relay port (a listener standing in for it here)
    lst = socket.socket()
    lst.bind(("127.0.0.1", 0))
    lst.listen(1)
    old_rtsp, fos.rtsp_port = fos.rtsp_port, lst.getsockname()[1]
    try:
        c = socket.create_connection(("127.0.0.1", fos.port), timeout=5)
        c.sendall(f"OPTIONS rtsp://127.0.0.1:{fos.port}/videoMain RTSP/1.0\r\nCSeq: 1\r\n\r\n".encode())
        lst.settimeout(5)
        s2, _ = lst.accept()
        s2.settimeout(5)
        got = s2.recv(1024)
        s2.sendall(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
        back = c.recv(1024)
        check("foscam: RTSP on the web port reaches the relay", got.startswith(b"OPTIONS rtsp://") and back.startswith(b"RTSP/1.0 200"), (got, back))
        c.close()
        s2.close()
    finally:
        fos.rtsp_port = old_rtsp
        lst.close()
    ctl(fos, "quirk", set="motionoff")
    check("foscam: quirk motionoff -> 0", b"<motionDetectAlarm>0</motionDetectAlarm>" in cgi("getDevState")[1])
    ctl(fos, "quirk", set="")

    # ISAPI
    st, _, hd = get(url(abus, "/ISAPI/System/deviceInfo"))
    wa = hd.get_all("WWW-Authenticate") or []
    check("isapi: no auth -> 401 Digest + Basic", st == 401 and wa[0].startswith("Digest") and any(w.startswith("Basic") for w in wa), (st, wa))
    op = digest_opener(abus)
    st, body, _ = get(url(abus, "/ISAPI/System/deviceInfo"), opener=op)
    check("isapi: deviceInfo (digest)", st == 200 and b"<model>TVIP11561</model>" in body and b"<deviceName>Garden</deviceName>" in body, body)
    st, body, _ = get(url(abus, "/ISAPI/Streaming/channels"), opener=op)
    check("isapi: channels 101/102", st == 200 and b"<id>101</id>" in body and b"<id>102</id>" in body)
    st, body, _ = get(url(abus, "/ISAPI/Event/triggers"), opener=op)
    check("isapi: triggers notify center", b"<notificationMethod>center</notificationMethod>" in body)
    st, body, _ = get(url(abus, "/ISAPI/Security/adminAccesses"), opener=op)
    check("isapi: adminAccesses names the RTSP port", st == 200 and
          f"<protocol>RTSP</protocol>\n<portNo>{abus.rtsp_port}</portNo>".encode() in body, body)
    basic = urllib.request.Request(url(abus, "/ISAPI/System/deviceInfo"),
                                   headers={"Authorization": "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()})
    check("isapi: basic accepted", urllib.request.urlopen(basic, timeout=5).status == 200)

    def reader(resp):
        """Lines of a streaming answer in a queue (b"" at the end), read by a thread."""
        q = queue.Queue()

        def run():
            try:
                while True:
                    line = resp.readline()
                    q.put(line)
                    if not line:
                        return
            except OSError:
                q.put(b"")
        threading.Thread(target=run, daemon=True).start()
        return q

    def read_parts(q, until, timeout):
        """EventNotificationAlert parts as (eventType, eventState) until `until(parts)` or timeout."""
        parts, end = [], time.time() + timeout
        while time.time() < end and not until([tuple(p) for p in parts]):
            try:
                line = q.get(timeout=0.2)
            except queue.Empty:
                continue
            if not line:
                parts.append(("EOF", ""))
                break
            m = re.search(rb"<eventType>(\w+)</eventType>", line)
            if m:
                parts.append([m.group(1).decode(), None])
            m = re.search(rb"<eventState>(\w+)</eventState>", line)
            if m and parts:
                parts[-1][1] = m.group(1).decode()
        return [tuple(p) for p in parts]

    resp = op.open(url(abus, "/ISAPI/Event/notification/alertStream"), timeout=10)
    check("isapi: alertStream multipart/mixed", resp.headers.get_content_type() == "multipart/mixed" and
          resp.headers.get_param("boundary") == "boundary", resp.headers)
    resp = reader(resp)
    p = read_parts(resp, lambda ps: ("videoloss", "inactive") in ps, 3)
    check("isapi: heartbeat videoloss inactive", ("videoloss", "inactive") in p, p)
    ctl(abus, "motion", on=1)
    p = read_parts(resp, lambda ps: ps.count(("VMD", "active")) >= 2, 4)
    check("isapi: VMD active pulses", p.count(("VMD", "active")) >= 2, p)
    ctl(abus, "motion", on=0)
    p = read_parts(resp, lambda ps: ("VMD", "inactive") in ps, 3)
    check("isapi: VMD inactive", ("VMD", "inactive") in p, p)
    ctl(abus, "motion", on=1, kind="pir", secs=0.3)
    p = read_parts(resp, lambda ps: ("PIR", "inactive") in ps, 3)
    check("isapi: PIR active then inactive (secs)", ("PIR", "active") in p and ("PIR", "inactive") in p, p)
    ctl(abus, "quirk", set="noinactive")
    ctl(abus, "motion", on=1)
    ctl(abus, "motion", on=0)
    p = read_parts(resp, lambda ps: False, 1.2)
    check("isapi: quirk noinactive", ("VMD", "active") in p and ("VMD", "inactive") not in p, p)
    ctl(abus, "quirk", set="")
    ctl(abus, "drop")
    p = read_parts(resp, lambda ps: ("EOF", "") in ps, 3)
    check("isapi: drop ends the stream", ("EOF", "") in p, p)

    # ONVIF
    def soap(cam, op_xml, auth=True, path="/onvif/device_service", clock=None, timeout=10, pw=PASSWORD):
        hdr = ""
        if auth:
            nonce = os.urandom(16)
            created = iso(time.time() + (cam.clock if clock is None else clock))
            dig = base64.b64encode(hashlib.sha1(nonce + created.encode() + pw.encode()).digest()).decode()
            hdr = ('<s:Header><Security xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">'
                   f"<UsernameToken><Username>{USER}</Username><Password Type=\"http://docs.oasis-open.org/wss/2004/01/"
                   f"oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{dig}</Password><Nonce>{base64.b64encode(nonce).decode()}"
                   f'</Nonce><Created xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{created}'
                   "</Created></UsernameToken></Security></s:Header>")
        env = (f'<?xml version="1.0"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" '
               f'xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:trt="http://www.onvif.org/ver10/media/wsdl" '
               f'xmlns:tev="http://www.onvif.org/ver10/events/wsdl" xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">{hdr}'
               f"<s:Body>{op_xml}</s:Body></s:Envelope>")
        return get(url(cam, path), data=env.encode(), timeout=timeout)

    st, body, _ = soap(abus, "<tds:GetSystemDateAndTime/>", auth=False)
    check("onvif: GetSystemDateAndTime unauth", st == 200 and b"UTCDateTime" in body)
    onv.clock = 1740.0
    st, body, _ = soap(onv, "<tds:GetSystemDateAndTime/>", auth=False)
    root = ET.fromstring(body)
    t = (int(text_local(root, "Hour")), int(text_local(root, "Minute")))
    exp = time.gmtime(time.time() + 1740)
    check("onvif: clock offset in GetSystemDateAndTime", t == (exp.tm_hour, exp.tm_min) or t[1] == (exp.tm_min - 1) % 60, (t, exp))
    st, body, _ = soap(onv, "<tds:GetDeviceInformation/>", clock=0.0)
    check("onvif: token with the NAS clock refused (offset 29 min)", st == 400 and b"NotAuthorized" in body, body)
    st, body, _ = soap(onv, "<tds:GetDeviceInformation/>")
    check("onvif: token with the measured offset accepted", st == 200 and b"<tds:Model>ONVIF-S</tds:Model>" in body, body)
    st, body, _ = soap(onv, "<tds:GetScopes/>")
    check("onvif: GetScopes names the camera", st == 200 and b"onvif://www.onvif.org/name/Driveway</tt:ScopeItem>" in body, body)
    onv.clock = 0.0
    st, body, _ = soap(abus, "<tds:GetDeviceInformation/>", auth=False)
    check("onvif: abus GetDeviceInformation needs auth", st == 400 and b"NotAuthorized" in body)
    st, body, _ = soap(fos, "<tds:GetDeviceInformation/>", auth=False)
    check("onvif: foscam GetDeviceInformation pre-auth", st == 200 and b"FI9831W" in body)
    st, body, _ = soap(abus, "<tds:GetDeviceInformation/>", pw="wrong")
    check("onvif: wrong password refused", st == 400 and b"NotAuthorized" in body)
    st, body, _ = soap(abus, "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>")
    check("onvif: GetCapabilities with events", st == 200 and b"/onvif/events_service" in body, body)
    st, body, _ = soap(fos, "<tds:GetServices><tds:IncludeCapability>false</tds:IncludeCapability></tds:GetServices>")
    check("onvif: foscam GetServices without events", st == 200 and b"media_service" in body and b"events_service" not in body, body)
    st, body, _ = soap(abus, "<trt:GetProfiles/>", path="/onvif/media_service")
    check("onvif: GetProfiles main+sub", body.count(b"<trt:Profiles ") == 2 and b"<tt:Width>640</tt:Width>" in body)
    st, body, _ = soap(abus, "<trt:GetStreamUri><trt:StreamSetup/><trt:ProfileToken>Profile_1</trt:ProfileToken></trt:GetStreamUri>",
                       path="/onvif/media_service")
    check("onvif: GetStreamUri", b"rtsp://127.0.0.1:18554/Streaming/Channels/101" in body, body)
    st, body, _ = soap(onv, "<trt:GetSnapshotUri><trt:ProfileToken>Profile_2</trt:ProfileToken></trt:GetSnapshotUri>", path="/onvif/media_service")
    snap = re.search(rb"<tt:Uri>([^<]+)</tt:Uri>", body)
    st2, jpg, _ = get(snap.group(1).decode(), opener=digest_opener(onv)) if snap else (0, b"", None)
    check("onvif: GetSnapshotUri + digest JPEG", st2 == 200 and jpg[:2] == b"\xff\xd8", body)
    ctl(abus, "quirk", set="wronghost")
    st, body, _ = soap(abus, "<trt:GetStreamUri><trt:ProfileToken>Profile_2</trt:ProfileToken></trt:GetStreamUri>", path="/onvif/media_service")
    check("onvif: quirk wronghost", f"rtsp://{NAT_HOST}:18554/Streaming/Channels/102".encode() in body, body)
    ctl(abus, "quirk", set="")
    st, body, _ = soap(fos, "<tev:CreatePullPointSubscription/>", path="/onvif/events_service")
    check("onvif: foscam has no PullPoint", st == 400 and b"ActionNotSupported" in body)

    def create(cam, term="PT60S"):
        st, body, _ = soap(cam, f"<tev:CreatePullPointSubscription><tev:InitialTerminationTime>{term}</tev:InitialTerminationTime>"
                                "</tev:CreatePullPointSubscription>", path="/onvif/events_service")
        m = re.search(rb"<wsa:Address>http://[^/]+(/onvif/subscription/\w+)</wsa:Address>", body)
        return m.group(1).decode() if m else None

    def pull(cam, sp, timeout="PT2S", http_timeout=10):
        st, body, _ = soap(cam, f"<tev:PullMessages><tev:Timeout>{timeout}</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>",
                           path=sp, timeout=http_timeout)
        return st, re.findall(rb'PropertyOperation="(\w+)".*?Name="(?:IsMotion|State)" Value="(\w+)"', body), body

    sp = create(onv)
    check("onvif: CreatePullPointSubscription", sp is not None)
    st, msgs, _ = pull(onv, sp)
    check("onvif: first pull Initialized IsMotion=false", msgs == [(b"Initialized", b"false")], msgs)
    t0 = time.time()
    threading.Timer(0.3, lambda: ctl(onv, "motion", on=1)).start()
    st, msgs, _ = pull(onv, sp, "PT10S")
    check("onvif: long poll wakes on motion (IsMotion=true)", msgs == [(b"Changed", b"true")] and time.time() - t0 < 3, msgs)
    ctl(onv, "motion", on=0)
    st, msgs, _ = pull(onv, sp)
    check("onvif: IsMotion=false", msgs == [(b"Changed", b"false")], msgs)
    t0 = time.time()
    st, msgs, _ = pull(onv, sp, "PT1S")
    check("onvif: empty pull after timeout", st == 200 and msgs == [] and 0.9 <= time.time() - t0 < 3, msgs)
    ctl(onv, "quirk", set="motionalarm")
    ctl(onv, "motion", on=1)
    st, _m, body = pull(onv, sp)
    check("onvif: quirk motionalarm topic", b"tns1:VideoSource/MotionAlarm" in body and b'Name="State" Value="true"' in body)
    ctl(onv, "motion", on=0)
    ctl(onv, "quirk", set="")
    pull(onv, sp)
    ctl(onv, "flood", n=5, gap=0.01)
    st, msgs, _ = pull(onv, sp)
    check("onvif: flood n=5 -> 10 changes", len(msgs) == 10 and msgs.count((b"Changed", b"true")) == 5, msgs)
    st, body, _ = soap(onv, "<wsnt:Renew><wsnt:TerminationTime>PT120S</wsnt:TerminationTime></wsnt:Renew>", path=sp)
    check("onvif: Renew", st == 200 and b"RenewResponse" in body and 115 < onv.info()["pullpoints"][sp.rsplit("/", 1)[1]] <= 120)
    res = {}
    def pending():
        try:
            res["r"] = pull(onv, sp, "PT10S", 10)
        except (OSError, http.client.HTTPException) as e:
            res["error"] = e
    th = threading.Thread(target=pending)
    th.start()
    time.sleep(0.3)
    ctl(onv, "drop")
    th.join(5)
    check("onvif: drop resets a pending PullMessages", "error" in res, res)
    st, body, _ = soap(onv, "<wsnt:Unsubscribe/>", path=sp)
    check("onvif: Unsubscribe", st == 200 and b"UnsubscribeResponse" in body and not onv.info()["pullpoints"])
    st, msgs, body = pull(onv, sp)
    check("onvif: pull after Unsubscribe -> fault", st == 400 and b"ResourceUnknownFault" in body)
    sp2 = create(onv, "PT1S")
    time.sleep(1.2)
    st, msgs, body = pull(onv, sp2)
    check("onvif: expired subscription -> fault", st == 400 and b"ResourceUnknownFault" in body)
    subs = [create(onv) for _ in range(MAX_PULLPOINTS)]
    check("onvif: 11th pull point refused", all(subs) and create(onv) is None)
    ctl(onv, "reboot")
    check("onvif: reboot forgets pull points", not onv.info()["pullpoints"])

    # faults
    ctl(fos, "fault", mode="wrongpass")
    check("fault wrongpass: foscam -2", result(cgi("getDevState")[1]) == -2)
    ctl(abus, "fault", mode="wrongpass")
    check("fault wrongpass: isapi 401", get(url(abus, "/ISAPI/System/deviceInfo"), opener=digest_opener(abus))[0] == 401)
    ctl(fos, "fault", mode="slow", delay=0.6)
    t0 = time.time()
    cgi("getDevState")
    check("fault slow: answer delayed", time.time() - t0 >= 0.6)
    ctl(fos, "fault", mode="reset")
    try:
        cgi("getDevState")
        check("fault reset: connection reset", False, "answered")
    except (ConnectionError, urllib.error.URLError, http.client.HTTPException, OSError):
        check("fault reset: connection reset", True)
    for c in (fos, abus):
        ctl(c, "fault", mode="none")
    check("fault none: back to normal", result(cgi("getDevState")[1]) == 0)
    st, body, _ = get(url(onv, "/_ctl"))
    check("ctl: state of all cameras", st == 200 and len(json.loads(body)) == 3)
    st, body, _ = ctl(onv, "quirk", set="bogus")
    check("ctl: unknown quirk refused", st == 400)

    # WS-Discovery
    wsd = start_wsd("127.0.0.1", 0)
    c = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    c.settimeout(2)
    probe = ('<?xml version="1.0"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" '
             'xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" '
             'xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><e:Header><w:MessageID>uuid:selftest-probe</w:MessageID>'
             "<w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe"
             "</w:Action></e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>")
    c.sendto(probe.encode(), wsd.getsockname())
    got = []
    try:
        while len(got) < 3:
            got.append(c.recvfrom(65535)[0])
    except socket.timeout:
        pass
    check("wsd: 3 ProbeMatches, RelatesTo, XAddrs", len(got) == 3 and all(b"uuid:selftest-probe" in g and b"/onvif/device_service" in g for g in got)
          and any(b"Profile/Streaming" in g for g in got), len(got))

    # RTSP relay (fake RTP, no ffmpeg)
    with tempfile.TemporaryDirectory() as d:
        sdpf = os.path.join(d, "main.sdp")
        with open(sdpf, "w") as f:
            f.write("v=0\no=- 0 0 IN IP4 127.0.0.1\ns=No Name\nc=IN IP4 127.0.0.1\nt=0 0\na=tool:libavformat\n"
                    "m=video 0 RTP/AVP 96\na=rtpmap:96 H264/90000\na=fmtp:96 packetization-mode=1\n")
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.bind(("127.0.0.1", 0))
        udp_port = u.getsockname()[1]
        u.close()
        relay = Relay("127.0.0.1", 0, [f"main={udp_port}:{sdpf}"])
        tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)

        def rtp(seq, nal):
            return struct.pack("!BBHII", 0x80, 96, seq, seq * 3600, 0x1234) + bytes([nal]) + b"x" * 20

        tx.sendto(rtp(0, 0x41), ("127.0.0.1", udp_port))   # end of an older GOP: not sent
        tx.sendto(rtp(1, 0x18)[:13] + b"\x00\x05\x67" + b"x" * 8, ("127.0.0.1", udp_port))  # STAP-A with SPS: GOP start
        tx.sendto(rtp(2, 0x65), ("127.0.0.1", udp_port))   # IDR
        time.sleep(0.2)
        s = socket.create_connection(("127.0.0.1", relay.port), timeout=3)
        f = s.makefile("rb")

        def req(method, uri, cseq, extra=""):
            s.sendall(f"{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n{extra}\r\n".encode())
            head = {}
            status = f.readline().decode()
            while True:
                ln = f.readline().decode()
                if ln in ("\r\n", ""):
                    break
                k, _, v = ln.partition(":")
                head[k.strip().lower()] = v.strip()
            body = f.read(int(head.get("content-length", 0))).decode() if head.get("content-length") else ""
            return status, head, body

        base = f"rtsp://127.0.0.1:{relay.port}/Streaming/Channels/101"
        status, head, _ = req("DESCRIBE", base, 1)
        check("rtsp: DESCRIBE without auth -> 401 Digest", " 401 " in status and "Digest" in head.get("www-authenticate", ""), status)
        nonce = parse_auth_params(head["www-authenticate"][7:])["nonce"]

        def authz(method, uri):
            r = md5(f"{md5(f'{USER}:fakecam:{PASSWORD}')}:{nonce}:{md5(f'{method}:{uri}')}")
            return f'Authorization: Digest username="{USER}", realm="fakecam", nonce="{nonce}", uri="{uri}", response="{r}"\r\n'

        status, head, sdp = req("DESCRIBE", base, 2, authz("DESCRIBE", base))
        check("rtsp: DESCRIBE (digest) SDP", " 200 " in status and "a=control:trackID=0" in sdp and "H264/90000" in sdp, (status, sdp))
        status, _, _ = req("SETUP", base + "/trackID=0", 3, authz("SETUP", base + "/trackID=0") + "Transport: RTP/AVP;unicast;client_port=5000-5001\r\n")
        check("rtsp: SETUP UDP -> 461", " 461 " in status, status)
        status, head, _ = req("SETUP", base + "/trackID=0", 4, authz("SETUP", base + "/trackID=0") + "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n")
        check("rtsp: SETUP TCP interleaved", " 200 " in status and "interleaved=0-1" in head.get("transport", ""), (status, head))
        sess = head.get("session", "").split(";")[0]
        status, head, _ = req("PLAY", base, 5, authz("PLAY", base) + f"Session: {sess}\r\n")
        check("rtsp: PLAY with RTP-Info", " 200 " in status and "seq=1" in head.get("rtp-info", ""), (status, head))
        tx.sendto(rtp(3, 0x41), ("127.0.0.1", udp_port))
        seqs = []
        try:
            while len(seqs) < 3:
                hdr = f.read(4)
                if hdr[:1] != b"$":
                    break
                pkt = f.read(struct.unpack("!H", hdr[2:])[0])
                seqs.append(struct.unpack("!H", pkt[2:4])[0])
        except socket.timeout:
            pass
        check("rtsp: GOP cache then live packets", seqs == [1, 2, 3], seqs)
        s.close()
    ok = all(results)
    print(f"\n{sum(results)}/{len(results)} checks passed", flush=True)
    return 0 if ok else 1


# ---------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0], formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", type=int, default=18780, help="first camera's HTTP port (default 18780)")
    ap.add_argument("--cameras", default="foscam,abus,onvif", help="kinds, comma separated: foscam, abus, onvif")
    ap.add_argument("--bind", default="127.0.0.1")
    ap.add_argument("--rtsp-port", type=int, default=18554, help="RTSP port the cameras announce (fakecam-rtsp.sh)")
    ap.add_argument("--wsd", type=int, nargs="?", const=3702, help="answer WS-Discovery probes on this UDP port (default 3702)")
    ap.add_argument("--wsd-multicast", type=int, metavar="PORT", help="also answer Probes sent to the WS-Discovery group on this UDP port")
    ap.add_argument("--clock-offset", action="append", default=[], metavar="CAM=SECS")
    ap.add_argument("--fault", action="append", default=[], metavar="CAM=MODE")
    ap.add_argument("--quirk", action="append", default=[], metavar="CAM=A,B")
    ap.add_argument("--heartbeat", type=float, default=5.0, help="ISAPI videoloss heartbeat seconds")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--rtsp-relay", type=int, metavar="PORT", help="run as the RTSP relay of fakecam-rtsp.sh instead")
    ap.add_argument("--stream", action="append", default=[], metavar="NAME=UDPPORT:SDPFILE")
    ap.add_argument("--rtsp-anon", action="store_true", help="RTSP relay without Digest")
    a = ap.parse_args()
    if a.selftest:
        sys.exit(selftest())
    if a.rtsp_relay is not None:
        r = Relay(a.bind, a.rtsp_relay, a.stream, a.rtsp_anon)
        print(f"fakecam RTSP relay on rtsp://{a.bind}:{r.port}/ streams {sorted(r.streams)}"
              f"{'' if a.rtsp_anon else f' (digest {USER})'}", flush=True)
        threading.Event().wait()
    start_cameras([k.strip() for k in a.cameras.split(",") if k.strip()], a.port, a.bind, a.rtsp_port)
    for c in CAMS.values():
        c.heartbeat = a.heartbeat

    def per_cam(items, apply):
        for it in items:
            name, _, val = it.partition("=")
            if name not in CAMS:
                raise SystemExit(f"no camera {name} ({', '.join(CAMS)})")
            apply(CAMS[name], val)

    per_cam(a.clock_offset, lambda c, v: setattr(c, "clock", float(v)))
    per_cam(a.fault, lambda c, v: setattr(c, "fault", v))
    per_cam(a.quirk, lambda c, v: setattr(c, "quirks", {x for x in v.split(",") if x} & QUIRKS))
    if a.wsd is not None:
        start_wsd(a.bind, a.wsd)
    if a.wsd_multicast is not None:
        start_wsd_multicast(a.bind, a.wsd_multicast)
    for c in CAMS.values():
        print(f"fakecam {c.name} ({c.kind}) on http://{a.bind}:{c.port}/  rtsp :{c.rtsp_port}{c.streams[0][2]}", flush=True)
    if a.wsd is not None:
        print(f"WS-Discovery on udp {a.bind}:{a.wsd}", flush=True)
    print(f"credentials {USER} / {PASSWORD} (test only); control: POST http://{a.bind}:{a.port}/_ctl/<cam>/motion?on=1", flush=True)
    threading.Event().wait()


if __name__ == "__main__":
    main()
