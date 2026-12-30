#!/usr/bin/env python3
"""Copies cratekeeper star ratings (ID3v2 POPM in MP3s) into Navidrome and keeps one
"★ Alltime Favs" smart playlist per genre folder, like cratekeeper's rekordbox export."""
import hashlib
import json
import os
import secrets
import sys
import urllib.parse
import urllib.request
from pathlib import Path

MUSIC = Path(os.environ.get("MUSIC_DIR", "/music"))
URL = os.environ.get("NAVIDROME_URL", "http://navidrome:4533").rstrip("/")
# The Electronic library lives on the NAS only as cratekeeper's backup copy.
# Root -> playlist name prefix; Commercial stays apart like in rekordbox (it has House and Trance too).
GENRE_ROOTS = {
    "02 Electronic": "",
    "02 Electronic Backup/Cratekeeper Backup/Library": "",
    "03 Commercial": "Commercial · ",
}
# cratekeeper's SKIP_TOP_LEVEL (library.rs): never genres.
NOT_GENRES = {name.lower() for name in (
    "00 New", "00_NEW_IN", "01 Sets", "01 App", "Genre Sorter.app", "Cratekeeper.app",
    "_REKORDBOX_M3U", "_BACKUP_ORGANIZE", "genre-sorter", "cratekeeper",
)}
FAVS = "★ Alltime Favs"
PAGE = 1000


def popm_stars(byte):
    """Same mapping as cratekeeper's popm_stars (Windows Media Player scale)."""
    for stars, low in ((5, 255), (4, 196), (3, 128), (2, 64), (1, 1)):
        if byte >= low:
            return stars
    return 0


def syncsafe(b):
    return (b[0] << 21) | (b[1] << 14) | (b[2] << 7) | b[3]


def read_popm_stars(path):
    """Stars from the first POPM frame of the file's ID3v2.3/2.4 tag, None without one."""
    with open(path, "rb") as f:
        header = f.read(10)
        if len(header) < 10 or header[:3] != b"ID3" or header[3] not in (3, 4):
            return None
        version, flags = header[3], header[5]
        tag = f.read(syncsafe(header[6:10]))
    if version == 3 and flags & 0x80:
        tag = tag.replace(b"\xff\x00", b"\xff")
    pos = 0
    if flags & 0x40:
        pos = syncsafe(tag[0:4]) if version == 4 else 4 + int.from_bytes(tag[0:4], "big")
    while pos + 10 <= len(tag):
        frame_id = tag[pos:pos + 4]
        if frame_id == b"\0\0\0\0":
            break
        raw = tag[pos + 4:pos + 8]
        size = syncsafe(raw) if version == 4 else int.from_bytes(raw, "big")
        frame_flags = tag[pos + 9]
        data = tag[pos + 10:pos + 10 + size]
        pos += 10 + size
        if frame_id != b"POPM":
            continue
        if version == 4 and frame_flags & 0x02:
            data = data.replace(b"\xff\x00", b"\xff")
        if version == 4 and frame_flags & 0x01:
            data = data[4:]  # data length indicator
        end = data.find(b"\0")
        if end < 0 or end + 1 >= len(data):
            return None
        return popm_stars(data[end + 1])
    return None


def is_genre(name):
    """cratekeeper's could_be_genre."""
    return not name.startswith((".", "_")) and name.lower() not in NOT_GENRES


def genre_rules(music):
    """Playlist name -> smart playlist rules, one per genre folder name across GENRE_ROOTS."""
    folders = {}
    for root, prefix in GENRE_ROOTS.items():
        base = music / root
        if not base.is_dir():
            continue
        for genre in sorted(p.name for p in base.iterdir() if p.is_dir() and is_genre(p.name)):
            folders.setdefault(prefix + genre.strip(), []).append(f"{root}/{genre}/")
    return {
        f"{FAVS} · {genre}": {
            "all": [
                {"any": [{"startsWith": {"filepath": prefix}} for prefix in prefixes]},
                {"is": {"rating": 5}},
            ],
            "sort": "artist,title",
        }
        for genre, prefixes in folders.items()
    }


def relative(path, music):
    path = str(path)
    prefix = str(music).rstrip("/") + "/"
    return path[len(prefix):] if path.startswith(prefix) else path.lstrip("/")


class Navidrome:
    def __init__(self, url, user, password):
        self.url, self.user, self.password = url, user, password
        body = self._request("POST", "/auth/login", {"username": user, "password": password})
        self.token = body["token"]

    def _request(self, method, path, body=None, headers=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.url + path, data=data, method=method, headers=headers or {})
        if data is not None:
            req.add_header("Content-Type", "application/json")
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.load(resp)

    def api(self, method, path, body=None):
        return self._request(method, "/api" + path, body, {"X-ND-Authorization": f"Bearer {self.token}"})

    def songs(self):
        start = 0
        while True:
            page = self.api("GET", f"/song?_start={start}&_end={start + PAGE}&_sort=path&_order=ASC")
            yield from page
            if len(page) < PAGE:
                return
            start += PAGE

    def playlists(self):
        return self.api("GET", "/playlist?_start=0&_end=10000")

    def create_playlist(self, name, rules):
        self.api("POST", "/playlist", {"name": name, "rules": rules, "public": False})

    def set_rating(self, song_id, stars):
        salt = secrets.token_hex(8)
        query = urllib.parse.urlencode({
            "u": self.user, "s": salt, "t": hashlib.md5((self.password + salt).encode()).hexdigest(),
            "v": "1.16.1", "c": "cratekeeper-sync", "f": "json", "id": song_id, "rating": stars,
        })
        body = self._request("GET", f"/rest/setRating.view?{query}")["subsonic-response"]
        if body.get("status") != "ok":
            raise RuntimeError(f"setRating {song_id}: {body.get('error')}")


def sync_ratings(nd, music, read=read_popm_stars):
    changed = failed = 0
    for song in nd.songs():
        if not song.get("path", "").lower().endswith(".mp3"):
            continue
        rel = relative(song["path"], music)
        try:
            stars = read(music / rel)
        except OSError as e:
            print(f"skip {rel}: {e}", file=sys.stderr)
            failed += 1
            continue
        # shortcut: files without POPM keep their Navidrome rating, so un-rating in cratekeeper
        # does not clear it here; upgrade if cratekeeper becomes the only place you rate.
        if stars and stars != (song.get("rating") or 0):
            nd.set_rating(song["id"], stars)
            changed += 1
    return changed, failed


def sync_playlists(nd, music):
    existing = {p["name"] for p in nd.playlists() if p.get("ownerName") == nd.user}
    created = 0
    for name, rules in genre_rules(music).items():
        if name not in existing:
            nd.create_playlist(name, rules)
            created += 1
    return created


def main():
    nd = Navidrome(URL, os.environ["NAVIDROME_USER"], os.environ["NAVIDROME_PASSWORD"])
    changed, failed = sync_ratings(nd, MUSIC)
    created = sync_playlists(nd, MUSIC)
    print(f"ratings updated: {changed}, unreadable files: {failed}, playlists created: {created}")


if __name__ == "__main__":
    main()
