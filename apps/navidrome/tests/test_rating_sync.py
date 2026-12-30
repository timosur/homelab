import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "rating-sync.py"
spec = importlib.util.spec_from_file_location("rating_sync", SCRIPT)
rs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rs)

# cratekeeper's POPM_BY_STARS, the bytes it writes for 0..5 stars.
POPM_BY_STARS = [0, 1, 64, 128, 196, 255]


def syncsafe(n):
    return bytes([(n >> 21) & 0x7F, (n >> 14) & 0x7F, (n >> 7) & 0x7F, n & 0x7F])


def frame(version, frame_id, data):
    size = syncsafe(len(data)) if version == 4 else len(data).to_bytes(4, "big")
    return frame_id + size + b"\0\0" + data


def mp3(version, *frames, padding=64):
    body = b"".join(frames) + b"\0" * padding
    return b"ID3" + bytes([version, 0, 0]) + syncsafe(len(body)) + body + b"\xff\xfb audio"


def popm(byte):
    return b"Windows Media Player 9 Series\0" + bytes([byte]) + b"\0\0\0\0"


class ReadPopm(unittest.TestCase):
    def read(self, content):
        with tempfile.NamedTemporaryFile(suffix=".mp3") as f:
            f.write(content)
            f.flush()
            return rs.read_popm_stars(f.name)

    def test_reads_every_star_count_cratekeeper_writes_in_v23_and_v24(self):
        for version in (3, 4):
            for stars, byte in enumerate(POPM_BY_STARS):
                title = frame(version, b"TIT2", b"\x03Song")
                with self.subTest(version=version, stars=stars):
                    self.assertEqual(self.read(mp3(version, title, frame(version, b"POPM", popm(byte)))), stars)

    def test_frame_sizes_above_127_are_syncsafe_in_v24(self):
        art = frame(4, b"APIC", b"\0" * 300)
        self.assertEqual(self.read(mp3(4, art, frame(4, b"POPM", popm(255)))), 5)

    def test_no_popm_or_no_tag_is_none(self):
        self.assertIsNone(self.read(mp3(4, frame(4, b"TIT2", b"\x03Song"))))
        self.assertIsNone(self.read(b"\xff\xfb audio only"))


class GenreRules(unittest.TestCase):
    def test_one_playlist_per_genre_folder_electronic_roots_merge_commercial_apart(self):
        with tempfile.TemporaryDirectory() as d:
            music = Path(d)
            backup = "02 Electronic Backup/Cratekeeper Backup/Library"
            for folder in ("02 Electronic/Trance", f"{backup}/Trance", "03 Commercial/Trance",
                           "03 Commercial/Hands Up", "03 Commercial/.hidden", "01 Unsorted/House",
                           f"{backup}/00 New", f"{backup}/01 Sets", f"{backup}/_VINYL"):
                (music / folder).mkdir(parents=True)
            (music / "03 Commercial/loose.mp3").write_bytes(b"")
            rules = rs.genre_rules(music)
        self.assertEqual(sorted(rules), [f"{rs.FAVS} · Commercial · Hands Up", f"{rs.FAVS} · Commercial · Trance",
                                         f"{rs.FAVS} · Trance"])
        trance = rules[f"{rs.FAVS} · Trance"]["all"]
        self.assertEqual(trance[0]["any"], [{"startsWith": {"filepath": "02 Electronic/Trance/"}},
                                           {"startsWith": {"filepath": f"{backup}/Trance/"}}])
        self.assertEqual(rules[f"{rs.FAVS} · Commercial · Trance"]["all"][0]["any"],
                         [{"startsWith": {"filepath": "03 Commercial/Trance/"}}])
        self.assertEqual(trance[1], {"is": {"rating": 5}})


class FakeNavidrome:
    user = "me"

    def __init__(self, songs, playlists=()):
        self._songs, self._playlists = songs, list(playlists)
        self.rated, self.created = [], []

    def songs(self):
        return iter(self._songs)

    def playlists(self):
        return self._playlists

    def set_rating(self, song_id, stars):
        self.rated.append((song_id, stars))

    def create_playlist(self, name, rules):
        self.created.append(name)


class Sync(unittest.TestCase):
    def test_only_rated_files_that_differ_are_pushed(self):
        file_stars = {"a.mp3": 5, "b.mp3": 3, "c.mp3": None, "d.mp3": 4}
        nd = FakeNavidrome([
            {"id": "a", "path": "/music/a.mp3", "rating": 0},
            {"id": "b", "path": "b.mp3", "rating": 3},   # already equal
            {"id": "c", "path": "c.mp3", "rating": 2},   # no POPM: Navidrome rating kept
            {"id": "d", "path": "d.mp3"},
            {"id": "e", "path": "e.flac", "rating": 0},  # cratekeeper only rates MP3s
        ])
        changed, failed = rs.sync_ratings(nd, Path("/music"), read=lambda p: file_stars[p.name])
        self.assertEqual(nd.rated, [("a", 5), ("d", 4)])
        self.assertEqual((changed, failed), (2, 0))

    def test_unreadable_files_are_counted_not_fatal(self):
        def read(path):
            raise OSError("gone")
        nd = FakeNavidrome([{"id": "a", "path": "a.mp3", "rating": 0}])
        self.assertEqual(rs.sync_ratings(nd, Path("/music"), read=read), (0, 1))

    def test_only_missing_playlists_of_this_user_are_created(self):
        with tempfile.TemporaryDirectory() as d:
            for genre in ("Pop", "Rock"):
                (Path(d) / "02 Electronic" / genre).mkdir(parents=True)
            nd = FakeNavidrome([], [{"name": f"{rs.FAVS} · Pop", "ownerName": "me"},
                                    {"name": f"{rs.FAVS} · Rock", "ownerName": "someone-else"}])
            self.assertEqual(rs.sync_playlists(nd, Path(d)), 1)
        self.assertEqual(nd.created, [f"{rs.FAVS} · Rock"])


if __name__ == "__main__":
    unittest.main()
