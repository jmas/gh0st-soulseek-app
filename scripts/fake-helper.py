#!/usr/bin/env python3
"""A stand-in network helper for screenshots and UI work.

It speaks the same tab-separated protocol as `cpz-soulseekd`, but invents
the network: a login always succeeds, a search streams made-up results,
and a download walks from queued to done. Point the app at it:

    cargo build
    CPZ_SOULSEEK_HELPER=$PWD/scripts/fake-helper.py \\
      ./target/debug/cpz-soulseek --sim frames

The real helper is never used here, so no account and no network are
needed. Not installed with the app.
"""

import os
import socket
import sys
import time

fd = int(os.environ.get("CPZ_LINK_FD", "-1"))
if fd < 3:
    sys.exit("CPZ_LINK_FD is not set")

sock = socket.socket(fileno=fd)
sock.setblocking(False)


def esc(text):
    out = []
    for ch in text:
        if ch in "%\t\n\r" or ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append("%%%02X" % ord(ch))
        else:
            out.append(ch)
    return "".join(out)


def unesc(text):
    out = bytearray()
    i = 0
    while i < len(text):
        if text[i] == "%" and i + 2 < len(text):
            try:
                out.append(int(text[i + 1 : i + 3], 16))
                i += 3
                continue
            except ValueError:
                pass
        out.extend(text[i].encode())
        i += 1
    return out.decode("utf-8", "replace")


def send(*fields):
    try:
        sock.send("\t".join(str(f) for f in fields).encode())
    except (BlockingIOError, InterruptedError):
        pass


PICKS = [
    ("Aphex Twin", "Selected Ambient Works 85-92", "Xtal.flac", 48_200_000, 1411),
    ("Boards of Canada", "Music Has the Right to Children", "Roygbiv.mp3", 8_900_000, 320),
    ("Autechre", "Amber", "Foil.mp3", 7_100_000, 320),
    ("Burial", "Untrue", "Archangel.mp3", 9_400_000, 320),
    ("Massive Attack", "Mezzanine", "Teardrop.flac", 41_000_000, 1411),
    ("Four Tet", "Rounds", "My Angel Rocks Back and Forth.mp3", 11_200_000, 256),
    ("Arovane", "Tides", "Theme de Yoko.mp3", 6_800_000, 192),
    ("Susumu Yokota", "Sakura", "Genshi.mp3", 10_100_000, 320),
]

state = {
    "online": False,
    "search": None,
    "hits": 0,
    "downloads": {},
    "next_token": 1,
}
started = time.time()
search_started = 0.0


def handle(fields):
    verb = fields[0]
    if verb == "login":
        send("state", "connecting", "")
        state["online"] = True
        send("state", "online", esc(unesc(fields[1])))
    elif verb == "logout":
        state["online"] = False
        state["downloads"].clear()
        send("dls_clear")
        send("state", "offline", "")
    elif verb == "search":
        query = unesc(fields[1])
        state["search"] = query
        state["hits"] = 0
        search_started = time.time()
        send("search", esc(query), "begin", "0")
    elif verb == "cancel_search":
        if state["search"] is not None:
            send("search", esc(state["search"]), "done", str(state["hits"]))
            state["query"] = state["search"]
            state["search"] = None
    elif verb == "download":
        user = unesc(fields[1])
        path = unesc(fields[2])
        size = int(fields[3])
        token = state["next_token"]
        state["next_token"] += 1
        state["downloads"][token] = {
            "user": user,
            "path": path,
            "size": size,
            "bytes": 0,
            "state": "queued",
            "started": time.time(),
        }
        send("dl", token, esc(user), esc(path), "queued", 0, size, 0, "queue 2")
    elif verb == "cancel":
        user, path = unesc(fields[1]), unesc(fields[2])
        for token, dl in list(state["downloads"].items()):
            if dl["user"] == user and dl["path"] == path:
                dl["state"] = "cancelled"
                send("dl", token, esc(dl["user"]), esc(dl["path"]), "cancelled",
                     0, dl["size"], 0, "")
    elif verb == "clear":
        for token, dl in list(state["downloads"].items()):
            if dl["state"] in ("done", "failed", "cancelled"):
                del state["downloads"][token]
                send("dl_remove", token)
    elif verb == "quit":
        sys.exit(0)


while True:
    try:
        raw = sock.recv(8192)
    except (BlockingIOError, InterruptedError):
        raw = b""
    except ConnectionResetError:
        break
    if raw:
        handle(raw.decode("utf-8", "replace").split("\t"))

    now = time.time()
    if state["search"] is not None:
        if state["hits"] < len(PICKS) and now - search_started > 0.35 * (state["hits"] + 1):
            user, album, name, size, bitrate = PICKS[state["hits"]]
            path = "@@%s\\Music\\%s\\%s" % (user[:6], album, name)
            send("hit", esc(state["search"]), esc(user), size, bitrate,
                 state["hits"] % 3, 1_200_000, esc(path))
            state["hits"] += 1
        elif now - search_started > 3.0:
            send("search", esc(state["search"]), "done", str(state["hits"]))
            state["query"] = state["search"]
            state["search"] = None

    for token, dl in list(state["downloads"].items()):
        if dl["state"] == "queued" and now - dl["started"] > 1.0:
            dl["state"] = "active"
        if dl["state"] == "active":
            dl["bytes"] = min(dl["size"], int((now - dl["started"] - 1) * 900_000))
            if dl["bytes"] >= dl["size"]:
                dl["state"] = "done"
                send("dl", token, esc(dl["user"]), esc(dl["path"]), "done",
                     dl["size"], dl["size"], 0, "")
            else:
                send("dl", token, esc(dl["user"]), esc(dl["path"]), "active",
                     dl["bytes"], dl["size"], 900_000, "")

    time.sleep(0.08)
