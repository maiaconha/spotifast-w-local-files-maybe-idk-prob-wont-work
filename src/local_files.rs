//! The local files on this computer: which folders are read for them, what
//! is in them, and the `spotify:local:` URI each file is known by.
//!
//! Spotify's own app lists these under Local Files in Your Library, reads
//! them from the Downloads and music folders and any folder added to them,
//! a whole drive included, and shows a new file without a restart.
//!
//! librespot plays them, and names each by its tags, but its own search
//! gives up on a folder at the first subfolder it may not open. Every drive
//! has one (`System Volume Information`), so a whole drive came up empty.
//! [`LocalFiles::scan`] walks the folders itself, past whatever does not
//! open, and hands librespot only the folders it can read to the end
//! ([`LocalFiles::player_folders`]). The scan waits for the disk and runs on
//! the backend's runtime.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use librespot_playback::local_file::{LocalFileLookup, create_local_file_lookup};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};

use crate::api::models::{PlayableItem, Track};

pub const LOCAL_URI_PREFIX: &str = "spotify:local:";

/// The Local Files page as something to play, pin and sort by. It is
/// Spotifast's own: Spotify's `spotify:local-files` is refused by librespot,
/// so the page's songs play as a list and this only names where they are from.
pub const LOCAL_FILES_URI: &str = "spotifast:local-files";

/// The files to list. librespot itself passes over WAV and M4A, so those show
/// and play only in a build with `contrib/librespot/local-files.patch`; the rest
/// of a scan is the same without it. Spotify's own app also lists MP4 and
/// M4P: the first are mostly videos and the second are encrypted.
const AUDIO_EXTENSIONS: [&str; 4] = ["mp3", "flac", "wav", "m4a"];

/// How deep a folder may sit in a source. Deeper is a mistake or a loop.
const MAX_DEPTH: usize = 128;

/// How much may be copied for the player when a file can be neither read in
/// place nor linked; see [`Shelf`].
const MAX_COPIED: u64 = 4 << 30;

/// How often a scan going on tells what it has found.
const PROGRESS: Duration = Duration::from_secs(2);

/// One song in the local files folders.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalSong {
    pub track: Track,
    /// When the file arrived on this computer, as Spotify writes dates.
    pub added_at: Option<String>,
    /// When the file was last changed, which copying it keeps.
    pub file_date: Option<String>,
}

impl LocalSong {
    /// The song in the file at `path`, reading the disk. librespot as it is
    /// reads whole folders only; the patched one (`contrib/librespot`) one file.
    pub fn read(path: &Path) -> Option<Self> {
        #[cfg(patched_librespot)]
        let uri = librespot_playback::local_file::local_file_uri(path)?.to_uri();
        #[cfg(not(patched_librespot))]
        let uri = create_local_file_lookup(&[path.parent()?.to_path_buf()])
            .iter()
            .find_map(|(uri, found)| (found == path).then(|| uri.to_uri()))?;
        let (added_at, file_date) = dates(path);
        song(&uri, added_at, file_date)
    }
}

/// The files in the local files folders, found by the `spotify:local:` URI a
/// playlist lists each by.
#[derive(Default)]
pub struct LocalFiles {
    exact: HashMap<String, PathBuf>,
    /// The player's own lookup, so a song shows as playable exactly when the
    /// player would find a file for it, small differences included (#1116).
    player: LocalFileLookup,
    /// Where a file the player reads under another path really is.
    shelved: HashMap<PathBuf, PathBuf>,
    /// Every file as a song, the last to arrive first, and those that
    /// arrived together as they lie in their folders.
    songs: Vec<LocalSong>,
    player_folders: Vec<PathBuf>,
    left_out: usize,
    /// Tells this scan from every other one, for the views that cache rows.
    id: u64,
}

impl LocalFiles {
    /// The songs in `folders` and their subfolders, reading the disk. A file
    /// is read again only when it changed since an earlier scan. `shelf` is
    /// a folder of Spotifast's own, for the files the player cannot be
    /// pointed at where they are. `progress` gets what has been found so far
    /// after each of `folders` and every few seconds, as a large drive takes
    /// minutes to walk the first time; `None` is a scan that `stop` ended.
    pub fn scan(
        folders: &[PathBuf],
        shelf: &Path,
        stop: &AtomicBool,
        mut progress: impl FnMut(Self),
    ) -> Option<Self> {
        let mut walk = Walk {
            shelf: Shelf::new(shelf),
            stop,
            done: HashMap::new(),
            stack: Vec::new(),
            links: HashSet::new(),
            read: Vec::new(),
            songs: HashMap::new(),
            progress: &mut progress,
            shown: 0,
            wait: PROGRESS,
            last: Instant::now(),
        };
        let mut player_folders: Vec<PathBuf> = Vec::new();
        for folder in folders {
            let found = walk.source(folder);
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            player_folders.extend(found);
            player_folders = outermost(player_folders);
            // A folder that is done shows before the next one is walked.
            walk.tell();
        }
        walk.shelf.clear_others();
        Some(Self::read(player_folders, walk.shelf))
    }

    /// What librespot finds in `folders` and on the shelf, whose files it
    /// has read before.
    fn read(mut folders: Vec<PathBuf>, shelf: Shelf) -> Self {
        if !shelf.files.is_empty() {
            folders.push(shelf.folder);
        }
        let player = create_local_file_lookup(&folders);
        // librespot looks for MP4 too, whose sound would be listed as a song.
        let exact = player
            .iter()
            .filter(|(_, path)| is_audio(path))
            .map(|(uri, path)| {
                let path = shelf.files.get(path).map_or(path, PathBuf::as_path);
                (uri.to_uri(), path.to_path_buf())
            })
            .collect();
        Self {
            shelved: shelf.files,
            player_folders: folders,
            left_out: shelf.left_out,
            ..Self::new(exact, player)
        }
    }

    fn new(exact: HashMap<String, PathBuf>, player: LocalFileLookup) -> Self {
        let songs = exact
            .iter()
            .filter_map(|(uri, path)| {
                let (added_at, file_date) = dates(path);
                song(uri, added_at, file_date)
            })
            .collect();
        Self::listed(exact, player, songs)
    }

    fn listed(
        exact: HashMap<String, PathBuf>,
        player: LocalFileLookup,
        songs: Vec<LocalSong>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut songs = songs;
        songs.sort_by(|a, b| {
            // Dates are written alike, so as text they are in order.
            let place = |song: &LocalSong| exact.get(&song.track.uri);
            b.added_at
                .cmp(&a.added_at)
                .then_with(|| place(a).cmp(&place(b)))
        });
        Self {
            exact,
            player,
            songs,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            ..Self::default()
        }
    }

    /// The file `uri` plays from.
    pub fn get(&self, uri: &str) -> Option<&Path> {
        if let Some(path) = self.exact.get(&local_file_key(uri)) {
            return Some(path);
        }
        let path = self
            .player
            .get(&librespot_core::SpotifyUri::from_uri(uri).ok()?)?;
        Some(self.shelved.get(path).map_or(path, PathBuf::as_path))
    }

    /// The song listed for the file at `path`.
    pub fn song_at(&self, path: &Path) -> Option<&LocalSong> {
        let (uri, _) = self.exact.iter().find(|(_, file)| *file == path)?;
        self.songs.iter().find(|song| song.track.uri == *uri)
    }

    /// These files alone, for the player to find in the folders they are in.
    pub fn of(songs: Vec<(PathBuf, LocalSong)>) -> Self {
        let folders = songs
            .iter()
            .filter_map(|(path, _)| path.parent())
            // A whole drive holds folders that do not open: a scan sorts that
            // out, and the player waits for it.
            .filter(|folder| folder.parent().is_some())
            .map(Path::to_path_buf)
            .collect();
        let exact = songs
            .iter()
            .map(|(path, song)| (song.track.uri.clone(), path.clone()))
            .collect();
        let songs = songs.into_iter().map(|(_, song)| song).collect();
        Self {
            player_folders: outermost(folders),
            ..Self::listed(exact, LocalFileLookup::default(), songs)
        }
    }

    pub fn songs(&self) -> &[LocalSong] {
        &self.songs
    }

    pub fn len(&self) -> usize {
        self.exact.len()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// The folders the player finds these files in, each of which it can
    /// read to the end.
    pub fn player_folders(&self) -> &[PathBuf] {
        &self.player_folders
    }

    /// How many files were found but cannot be given to the player.
    pub fn left_out(&self) -> usize {
        self.left_out
    }

    /// The songs of these that lie in `folders`.
    pub fn within(&self, folders: &[PathBuf]) -> Self {
        let exact: HashMap<String, PathBuf> = self
            .exact
            .iter()
            .filter(|(_, path)| folders.iter().any(|folder| path.starts_with(folder)))
            .map(|(uri, path)| (uri.clone(), path.clone()))
            .collect();
        let songs = self
            .songs
            .iter()
            .filter(|song| exact.contains_key(&song.track.uri))
            .cloned()
            .collect();
        Self {
            player_folders: self.player_folders.clone(),
            ..Self::listed(exact, LocalFileLookup::default(), songs)
        }
    }

    /// The songs of these that lie in those of `folders` that are there now:
    /// a drive that is unplugged takes its songs along.
    pub fn here(&self, folders: &[PathBuf]) -> Self {
        let here = folders.iter().filter(|folder| folder.is_dir());
        self.within(&here.cloned().collect::<Vec<_>>())
    }

    /// What to keep for the next run: these, and the songs `before` had in
    /// folders that are not there now, which list at once when their drive is
    /// back instead of after it has been walked again. `None` when nothing is
    /// missing.
    pub fn with_missing(&self, before: &Self, folders: &[PathBuf]) -> Option<Self> {
        let gone = folders.iter().filter(|folder| !folder.is_dir());
        self.joined(&before.within(&gone.cloned().collect::<Vec<_>>()))
    }

    /// These with the songs of `other` that are new to them, or `None` when
    /// none is.
    pub fn joined(&self, other: &Self) -> Option<Self> {
        let new = |song: &&LocalSong| !self.exact.contains_key(&song.track.uri);
        let mut songs: Vec<LocalSong> = other.songs.iter().filter(new).cloned().collect();
        if songs.is_empty() {
            return None;
        }
        songs.extend(self.songs.iter().cloned());
        let mut exact = other.exact.clone();
        exact.extend(self.exact.clone());
        let folders = [self.player_folders(), other.player_folders()].concat();
        Some(Self {
            player_folders: outermost(folders),
            left_out: self.left_out,
            ..Self::listed(exact, LocalFileLookup::default(), songs)
        })
    }

    /// Whether a player that read `other` finds everything here.
    pub fn same_player(&self, other: &Self) -> bool {
        self.id == other.id
            || (self.exact == other.exact && self.player_folders == other.player_folders)
    }

    /// Whether `other` found the same songs in the same files.
    pub fn same_files(&self, other: &Self) -> bool {
        self.exact == other.exact
            && self.player_folders == other.player_folders
            && self.left_out == other.left_out
    }

    /// The list as kept between runs, so that it shows at once while the
    /// folders are read again.
    pub fn encode(&self, folders: &[PathBuf]) -> Option<String> {
        let saved = Saved {
            folders: folders.to_vec(),
            songs: self
                .songs
                .iter()
                .filter_map(|song| {
                    Some(SavedSong {
                        uri: song.track.uri.clone(),
                        // A path that is no text cannot be written in JSON.
                        path: self.exact.get(&song.track.uri)?.to_str()?.to_owned(),
                        added_at: song.added_at.clone(),
                        file_date: song.file_date.clone(),
                    })
                })
                .collect(),
            player_folders: self.player_folders.clone(),
        };
        serde_json::to_string(&saved).ok()
    }

    /// The list an earlier run kept, as far as it lies in these `folders`:
    /// others may have been chosen since. `None` when nothing does.
    pub fn decode(text: &str, folders: &[PathBuf]) -> Option<Self> {
        let mut saved: Saved = serde_json::from_str(text).ok()?;
        if saved.folders != folders {
            let inside = |path: &Path| folders.iter().any(|folder| path.starts_with(folder));
            saved.songs.retain(|song| inside(Path::new(&song.path)));
            saved.player_folders.retain(|folder| inside(folder));
            if saved.songs.is_empty() {
                return None;
            }
        }
        let mut exact = HashMap::new();
        let mut songs = Vec::new();
        for entry in saved.songs {
            if let Some(song) = song(&entry.uri, entry.added_at, entry.file_date) {
                songs.push(song);
                exact.insert(entry.uri, PathBuf::from(entry.path));
            }
        }
        Some(Self {
            player_folders: saved.player_folders,
            ..Self::listed(exact, LocalFileLookup::default(), songs)
        })
    }
}

impl From<HashMap<String, PathBuf>> for LocalFiles {
    fn from(exact: HashMap<String, PathBuf>) -> Self {
        Self::new(exact, LocalFileLookup::default())
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    folders: Vec<PathBuf>,
    songs: Vec<SavedSong>,
    #[serde(default)]
    player_folders: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct SavedSong {
    uri: String,
    path: String,
    added_at: Option<String>,
    file_date: Option<String>,
}

/// Files read by an earlier run, kept so that a slow drive is read once and
/// not at every start: librespot forgets them when the app closes. Only a
/// patched librespot takes them back (`contrib/librespot`).
#[cfg(patched_librespot)]
pub mod index {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use librespot_core::SpotifyUri;
    use librespot_playback::local_file::{KnownFile, known_local_files, remember_local_files};
    use serde::{Deserialize, Serialize};

    use super::Saved;

    /// Raised when files are read in another way, so that all are read again,
    /// those that were no song before too.
    const VERSION: u32 = 1;

    #[derive(Default, Serialize, Deserialize)]
    struct Index {
        version: u32,
        files: Vec<Entry>,
    }

    #[derive(Serialize, Deserialize)]
    struct Entry {
        path: String,
        len: Option<u64>,
        /// Since 1970.
        modified: Duration,
        uri: Option<String>,
    }

    pub fn encode() -> Option<String> {
        let files = known_local_files().into_iter().filter_map(|file| {
            Some(Entry {
                path: file.path.to_str()?.to_owned(),
                len: file.len,
                modified: file.modified.duration_since(SystemTime::UNIX_EPOCH).ok()?,
                uri: file.uri.map(|uri| uri.to_uri()),
            })
        });
        let index = Index {
            version: VERSION,
            files: files.collect(),
        };
        serde_json::to_string(&index).ok()
    }

    /// Takes back what an earlier run kept in `index`. A version without one
    /// left only its `list` of songs, which tells the same of each.
    pub fn recall(index: &Path, list: &Path) {
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        let kept = read(index)
            .and_then(|text| serde_json::from_str::<Index>(&text).ok())
            .filter(|index| index.version == VERSION);
        let files = match kept {
            Some(index) => index.files,
            None => read(list)
                .and_then(|text| serde_json::from_str::<Saved>(&text).ok())
                .map(|saved| from_list(saved).collect())
                .unwrap_or_default(),
        };
        let files = files.into_iter().filter_map(|file| {
            Some(KnownFile {
                path: PathBuf::from(file.path),
                len: file.len,
                modified: SystemTime::UNIX_EPOCH.checked_add(file.modified)?,
                uri: match file.uri {
                    Some(uri) => Some(SpotifyUri::from_uri(&uri).ok()?),
                    None => None,
                },
            })
        });
        remember_local_files(files);
    }

    fn from_list(saved: Saved) -> impl Iterator<Item = Entry> {
        saved.songs.into_iter().filter_map(|song| {
            let changed: jiff::Timestamp = song.file_date?.parse().ok()?;
            Some(Entry {
                path: song.path,
                len: None,
                modified: Duration::from_secs(u64::try_from(changed.as_second()).ok()?),
                uri: Some(song.uri),
            })
        })
    }
}

/// The same with librespot as it is, which reads every file again.
#[cfg(not(patched_librespot))]
pub mod index {
    pub fn encode() -> Option<String> {
        None
    }

    pub fn recall(_: &std::path::Path, _: &std::path::Path) {}
}

fn song(uri: &str, added_at: Option<String>, file_date: Option<String>) -> Option<LocalSong> {
    let id = librespot_core::SpotifyUri::from_uri(uri).ok()?;
    let PlayableItem::Track(track) = crate::session_reads::local_track(&id, uri.to_owned())? else {
        return None;
    };
    Some(LocalSong {
        track,
        added_at,
        file_date,
    })
}

/// A walk through the sources that nothing on the way can end.
struct Walk<'a> {
    /// The songs right inside a folder that librespot cannot read to the end.
    shelf: Shelf,
    stop: &'a AtomicBool,
    /// Sources walked so far, by where they really are: Downloads is also
    /// on the drive it is on.
    done: HashMap<PathBuf, Found>,
    /// The folders being walked, by where they really are.
    stack: Vec<PathBuf>,
    /// Links followed so far, by where they lead.
    links: HashSet<PathBuf>,
    /// Folders with songs that librespot has read to the end, inner first.
    read: Vec<PathBuf>,
    /// The songs in them.
    songs: HashMap<String, PathBuf>,
    progress: &'a mut dyn FnMut(LocalFiles),
    /// How many songs `progress` was told of, and when.
    shown: usize,
    last: Instant,
    /// How long until it is told again.
    wait: Duration,
}

#[derive(Clone, Default)]
struct Found {
    /// librespot can read this folder and everything in it.
    readable: bool,
    /// The outermost readable folders that hold songs.
    folders: Vec<PathBuf>,
}

impl Walk<'_> {
    fn source(&mut self, folder: &Path) -> Vec<PathBuf> {
        let Ok(real) = folder.canonicalize() else {
            log::info!("a local files folder is not there: {}", folder.display());
            return Vec::new();
        };
        if !self.done.contains_key(&real) {
            let found = self.enter(folder, real.clone());
            self.done.insert(real.clone(), found);
        }
        self.done[&real].folders.clone()
    }

    fn enter(&mut self, folder: &Path, real: PathBuf) -> Found {
        if let Some(found) = self.done.get(&real) {
            return found.clone();
        }
        if self.stack.len() >= MAX_DEPTH || self.stack.contains(&real) {
            return Found::default();
        }
        self.stack.push(real);
        let found = self.visit(folder);
        self.stack.pop();
        found
    }

    fn visit(&mut self, folder: &Path) -> Found {
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) => {
                log::debug!("not looking for songs in {}: {error}", folder.display());
                return Found::default();
            }
        };
        let mut found = Found {
            readable: true,
            folders: Vec::new(),
        };
        let (mut songs, mut inside) = (Vec::new(), Vec::new());
        for entry in entries {
            let Ok(entry) = entry else {
                found.readable = false;
                continue;
            };
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                found.readable = false;
                continue;
            };
            if kind.is_dir() || (kind.is_symlink() && path.is_dir()) {
                if is_dull(&entry.file_name()) {
                    continue;
                }
                if self.skips(&path) {
                    found.readable = false;
                } else {
                    inside.push((path, entry.file_name(), kind.is_symlink()));
                }
            } else if is_audio(&path) {
                songs.push(path);
            }
        }
        // At the top of a drive the songs show before the rest is walked.
        if !found.readable {
            self.shelve(std::mem::take(&mut songs));
        }
        for (path, name, link) in inside {
            if self.stop.load(Ordering::Relaxed) {
                return Found::default();
            }
            let inner = match self.real(&path, &name, link) {
                Some(real) => self.enter(&path, real),
                None => Found::default(),
            };
            found.readable &= inner.readable;
            found.folders.extend(inner.folders);
        }
        if songs.is_empty() || self.stop.load(Ordering::Relaxed) {
            return found;
        }
        if found.readable {
            self.read_tags(folder);
            self.read.push(folder.to_path_buf());
            found.folders = vec![folder.to_path_buf()];
        } else {
            self.shelve(songs);
        }
        found
    }

    fn shelve(&mut self, songs: Vec<PathBuf>) {
        for song in songs {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Some(slot) = self.shelf.add(&song) {
                self.read_tags(&slot);
            }
        }
    }

    /// Reads the tags in `folder`. A folder at a time, as librespot holds a
    /// lock for the length of a scan, and a player starting meanwhile waits
    /// for it before it plays anything.
    fn read_tags(&mut self, folder: &Path) {
        let found = create_local_file_lookup(&[folder.to_path_buf()]);
        let songs = found.iter().filter(|(_, path)| is_audio(path));
        self.songs.extend(songs.map(|(uri, path)| {
            let path = self.shelf.files.get(path).map_or(path, PathBuf::as_path);
            (uri.to_uri(), path.to_path_buf())
        }));
        std::thread::sleep(Duration::from_millis(1));
        if self.last.elapsed() >= self.wait {
            self.tell();
        }
    }

    /// Tells `progress` of the songs found since the last time, if any.
    fn tell(&mut self) {
        if self.songs.len() <= self.shown {
            return;
        }
        let started = Instant::now();
        self.shown = self.songs.len();
        self.read = outermost(std::mem::take(&mut self.read));
        let mut player_folders = self.read.clone();
        if !self.shelf.files.is_empty() {
            player_folders.push(self.shelf.folder.clone());
        }
        (self.progress)(LocalFiles {
            player_folders,
            ..LocalFiles::new(self.songs.clone(), LocalFileLookup::default())
        });
        // A long list takes a while to put together, and the walk is to go on.
        self.wait = PROGRESS.max(started.elapsed() * 10);
        self.last = Instant::now();
    }

    /// Where the folder at `path` really is; `None` for a link that leads
    /// nowhere or was followed before.
    fn real(&mut self, path: &Path, name: &OsStr, link: bool) -> Option<PathBuf> {
        if !link {
            return self.stack.last().map(|parent| parent.join(name));
        }
        let real = path.canonicalize().ok()?;
        self.links.insert(real.clone()).then_some(real)
    }

    /// Deleted songs and the system's own files are not in anyone's library.
    fn skips(&self, path: &Path) -> bool {
        if path == self.shelf.folder {
            return true;
        }
        let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
            return false;
        };
        let name = name.to_lowercase();
        let parent = path.parent();
        let deleted = matches!(
            name.as_str(),
            "$recycle.bin" | "system volume information" | ".trash" | ".trashes"
        ) || name.starts_with(".trash-")
            || (name == "trash" && parent.is_some_and(|parent| parent.ends_with("share")));
        let top = parent.is_some_and(|parent| parent.parent().is_none());
        let system = if cfg!(windows) {
            matches!(
                name.as_str(),
                "windows"
                    | "recovery"
                    | "$winreagent"
                    | "windowsapps"
                    | "wpsystem"
                    | "wudownloadcache"
            )
        } else {
            matches!(name.as_str(), "proc" | "sys" | "dev" | "run")
        };
        deleted || (top && system)
    }
}

/// Folders that programs fill with thousands of others and nobody keeps songs
/// in. They open, so the player may come across them.
fn is_dull(name: &OsStr) -> bool {
    [".git", "node_modules", "__pycache__"]
        .iter()
        .any(|dull| name.eq_ignore_ascii_case(dull))
}

pub(crate) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            AUDIO_EXTENSIONS
                .iter()
                .any(|audio| extension.eq_ignore_ascii_case(audio))
        })
}

/// `folders` without those inside another of them.
fn outermost(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    let all: HashSet<PathBuf> = folders.iter().cloned().collect();
    let mut kept = HashSet::new();
    folders
        .into_iter()
        .filter(|folder| !folder.ancestors().skip(1).any(|outer| all.contains(outer)))
        .filter(|folder| kept.insert(folder.clone()))
        .collect()
}

/// A folder of Spotifast's own with the songs that lie right beside a folder
/// that does not open, as at the top of a drive. The player reads whole
/// folders only and would stop there, so it gets these from here: a link to
/// each, or a copy where the disk allows no link.
struct Shelf {
    folder: PathBuf,
    /// Each file on the shelf, and the file it stands for.
    files: HashMap<PathBuf, PathBuf>,
    left_out: usize,
    /// How much was copied, and the places in use.
    copied: u64,
    kept: HashSet<String>,
}

impl Shelf {
    fn new(folder: &Path) -> Self {
        Self {
            folder: folder.to_path_buf(),
            files: HashMap::new(),
            left_out: 0,
            copied: 0,
            kept: HashSet::new(),
        }
    }

    /// Puts `song` on the shelf, in the folder returned.
    fn add(&mut self, song: &Path) -> Option<PathBuf> {
        let (metadata, name) = (song.metadata().ok()?, song.file_name()?);
        // A changed file is another one here, and keeps its name, which a
        // song without a title goes by.
        let mut hash = Sha1::new();
        hash.update(song.as_os_str().as_encoded_bytes());
        hash.update(metadata.len().to_le_bytes());
        hash.update(format!("{:?}", metadata.modified().ok()));
        let slot: String = hash.finalize()[..10]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let folder = self.folder.join(&slot);
        let place = folder.join(name);
        if !place.exists() && !put(song, &place, metadata.len(), &mut self.copied) {
            self.left_out += 1;
            return None;
        }
        self.kept.insert(slot);
        self.files.insert(place, song.to_path_buf());
        Some(folder)
    }

    /// Clears away what an earlier scan put here and this one did not.
    fn clear_others(&self) {
        if self.left_out > 0 {
            log::warn!(
                "{} songs lie beside a folder that does not open and fit nowhere else",
                self.left_out
            );
        }
        if let Ok(slots) = std::fs::read_dir(&self.folder) {
            for slot in slots.flatten() {
                if !self
                    .kept
                    .contains(slot.file_name().to_string_lossy().as_ref())
                {
                    let _ = std::fs::remove_dir_all(slot.path());
                }
            }
        }
    }
}

/// Makes `place` the same file as `song`, or a copy of it.
fn put(song: &Path, place: &Path, len: u64, copied: &mut u64) -> bool {
    let Some(slot) = place.parent() else {
        return false;
    };
    if std::fs::create_dir_all(slot).is_err() {
        return false;
    }
    if std::fs::hard_link(song, place).is_ok() || symlink(song, place).is_ok() {
        return true;
    }
    if copied.saturating_add(len) > MAX_COPIED {
        return false;
    }
    // Copied under another name first: half a copy is no song.
    let part = slot.join("part");
    let done = std::fs::copy(song, &part).is_ok() && std::fs::rename(&part, place).is_ok();
    if done {
        *copied += len;
    } else {
        let _ = std::fs::remove_file(&part);
    }
    done
}

#[cfg(unix)]
fn symlink(song: &Path, place: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(song, place)
}

/// Windows allows this to administrators and in its developer mode.
#[cfg(windows)]
fn symlink(song: &Path, place: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(song, place)
}

/// When the file at `path` arrived here and when it was last changed. Not
/// every file system knows when a file was made; the change stands in then.
fn dates(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (None, None);
    };
    let date = |time: std::io::Result<std::time::SystemTime>| {
        let stamp = jiff::Timestamp::try_from(time.ok()?).ok()?;
        let second = jiff::Timestamp::from_second(stamp.as_second()).ok()?;
        Some(second.to_string())
    };
    let changed = date(metadata.modified());
    (
        date(metadata.created()).or_else(|| changed.clone()),
        changed,
    )
}

pub fn is_local(uri: &str) -> bool {
    uri.starts_with(LOCAL_URI_PREFIX)
}

/// A `spotify:local:` URI as the player keys it, parsed and written back as
/// librespot does; empty for any other URI.
pub(crate) fn local_file_key(uri: &str) -> String {
    if !is_local(uri) {
        return String::new();
    }
    librespot_core::SpotifyUri::from_uri(uri)
        .map(|uri| uri.to_uri())
        .unwrap_or_default()
}

/// The folders Settings offers with a switch each, as Spotify's own app does.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StandardFolders {
    pub downloads: Option<PathBuf>,
    pub music: Option<PathBuf>,
}

impl StandardFolders {
    /// This account's Downloads and music folders, the ones that exist. A
    /// Flatpak cannot see them, so there they are not offered.
    pub fn find() -> Self {
        let Some(dirs) = directories::UserDirs::new() else {
            return Self::default();
        };
        let existing = |path: Option<&Path>| path.filter(|path| path.is_dir()).map(Path::to_owned);
        Self {
            downloads: existing(dirs.download_dir()),
            music: existing(dirs.audio_dir()),
        }
    }

    pub fn contains(&self, folder: &Path) -> bool {
        [&self.downloads, &self.music]
            .into_iter()
            .flatten()
            .any(|standard| standard == folder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_tags::tests::{id3_text, mp3_with};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spotifast-local-files-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn put_song(path: &Path, title: &str, artist: &str, album: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let song = mp3_with(&[
            id3_text(b"TIT2", title),
            id3_text(b"TPE1", artist),
            id3_text(b"TALB", album),
        ]);
        std::fs::write(path, song).unwrap();
    }

    fn scan(folders: &[PathBuf], shelf: &Path) -> LocalFiles {
        LocalFiles::scan(folders, shelf, &AtomicBool::new(false), |_| {}).unwrap()
    }

    fn titles(files: &LocalFiles) -> Vec<&str> {
        let songs = files.songs().iter();
        let mut titles: Vec<&str> = songs.map(|song| song.track.name.as_str()).collect();
        titles.sort();
        titles
    }

    /// Every song listed has its file, and the player finds each in the
    /// folders it is given.
    fn assert_playable(files: &LocalFiles) {
        let player = create_local_file_lookup(files.player_folders());
        assert_eq!(player.len(), files.len());
        for song in files.songs() {
            let uri = &song.track.uri;
            assert!(song.track.is_local);
            assert!(song.added_at.is_some() && song.file_date.is_some());
            assert!(files.get(uri).is_some_and(Path::is_file), "{uri}");
            assert_eq!(&local_file_key(uri), uri);
            let id = librespot_core::SpotifyUri::from_uri(uri).unwrap();
            assert!(player.get(&id).is_some_and(Path::is_file), "{uri}");
        }
    }

    /// Several folders make one list, by title, each file with its own tags;
    /// a file without any goes by its name, and other files are left out.
    #[test]
    fn every_folder_adds_its_songs_to_one_list() {
        let root = folder("list");
        let (downloads, music) = (root.join("Downloads"), root.join("Music"));
        put_song(&downloads.join("b.mp3"), "b side", "Ana", "Sessão 1+1");
        put_song(&music.join("Album/a.MP3"), "Água", "Zé", "Rio");
        // The empty tag in front is left off.
        std::fs::write(music.join("Sem Tags.mp3"), &mp3_with(&[])[10..]).unwrap();
        std::fs::write(music.join("notes.txt"), b"not a song").unwrap();
        std::fs::write(music.join("broken.mp3"), b"not a song").unwrap();

        let shelf = root.join("shelf");
        let folders = [downloads.clone(), music.clone(), root.join("unplugged")];
        let mut partial = Vec::new();
        let files = LocalFiles::scan(&folders, &shelf, &AtomicBool::new(false), |files| {
            partial.push(files.len());
        })
        .unwrap();
        // Downloads shows before the next folder has been read.
        assert_eq!(partial, [1, 3]);
        assert_eq!(titles(&files), ["Sem Tags", "b side", "Água"]);
        assert_playable(&files);
        let songs = files.songs().iter();
        let song = songs
            .map(|song| &song.track)
            .find(|song| song.name == "Água");
        let song = song.unwrap();
        assert_eq!(song.artist_names(), "Zé");
        assert_eq!(song.album.as_ref().unwrap().name, "Rio");
        assert_eq!(files.player_folders(), [downloads.clone(), music]);

        // Only one folder left: only its songs.
        assert_eq!(titles(&scan(&[downloads], &shelf)), ["b side"]);
        // A stopped scan answers nothing rather than half a library.
        let stopped = LocalFiles::scan(&folders, &shelf, &AtomicBool::new(true), |_| {});
        assert!(stopped.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// What shows while a drive is walked is already whole: the songs at its
    /// top are listed as the files they are, and the player finds each.
    #[test]
    fn half_a_scan_lists_songs_that_play() {
        let root = folder("half");
        let (drive, usb) = (root.join("drive"), root.join("usb"));
        put_song(&drive.join("top.mp3"), "Top", "Ana", "One");
        put_song(&drive.join("Album/in.mp3"), "In", "Ana", "One");
        put_song(&drive.join("$RECYCLE.BIN/gone.mp3"), "Gone", "Ana", "One");
        put_song(&usb.join("more.mp3"), "More", "Ana", "One");
        // Nothing in here is music, however many folders it has.
        put_song(&drive.join("Code/.git/x.mp3"), "Object", "Ana", "One");
        let mut partial = Vec::new();
        let folders = [drive.clone(), usb];
        let shelf = root.join("shelf");
        LocalFiles::scan(&folders, &shelf, &AtomicBool::new(false), |files| {
            partial.push(files);
        })
        .unwrap();
        let first = &partial[0];
        assert_eq!(titles(first), ["In", "Top"]);
        let top = first.songs().iter().find(|song| song.track.name == "Top");
        let uri = &top.unwrap().track.uri;
        assert_eq!(first.get(uri), Some(drive.join("top.mp3").as_path()));
        assert_eq!(first.player_folders(), [drive.join("Album"), shelf]);

        // A list that is longer already gains the new songs and loses none.
        let last = &partial[1];
        let kept = last.within(std::slice::from_ref(&folders[1]));
        assert_eq!(titles(&kept.joined(first).unwrap()), ["In", "More", "Top"]);
        assert!(last.joined(first).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The drive that came up empty: a folder that does not open, or one of
    /// the system's, sits among the music. Everything around it is found,
    /// and what the player is given holds none of them.
    #[test]
    fn a_folder_that_does_not_open_hides_no_song_around_it() {
        let root = folder("drive");
        let drive = root.join("drive");
        std::fs::create_dir_all(drive.join("$RECYCLE.BIN/S-1-5-18")).unwrap();
        put_song(
            &drive.join("$RECYCLE.BIN/S-1-5-21/$R1.mp3"),
            "Deleted",
            "A",
            "B",
        );
        std::fs::create_dir_all(drive.join("System Volume Information")).unwrap();
        put_song(&drive.join("loose.mp3"), "Loose", "A", "B");
        put_song(&drive.join("Zebra/Album/one.mp3"), "One", "A", "B");
        put_song(&drive.join("Zebra/two.mp3"), "Two", "A", "B");
        put_song(&drive.join("Games/x/three.flac.mp3"), "Three", "A", "B");
        let locked = drive.join("Games/locked");
        std::fs::create_dir_all(&locked).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let shelf = root.join("shelf");
        let files = scan(std::slice::from_ref(&drive), &shelf);
        assert_eq!(titles(&files), ["Loose", "One", "Three", "Two"]);
        assert_playable(&files);
        assert_eq!(files.left_out(), 0);
        assert!(files.player_folders().contains(&drive.join("Zebra")));
        assert!(!files.player_folders().contains(&drive));
        // The song at the top of the drive is listed where it is, though the
        // player reads it from the shelf.
        let songs = files.songs().iter();
        let loose = songs
            .map(|song| &song.track)
            .find(|song| song.name == "Loose");
        let loose = loose.unwrap().uri.clone();
        assert_eq!(files.get(&loose), Some(drive.join("loose.mp3").as_path()));
        assert!(files.player_folders().contains(&shelf));

        // Gone from the drive, it leaves the shelf too.
        std::fs::remove_file(drive.join("loose.mp3")).unwrap();
        let files = scan(std::slice::from_ref(&drive), &shelf);
        assert_eq!(titles(&files), ["One", "Three", "Two"]);
        assert_eq!(std::fs::read_dir(&shelf).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A link back up the tree ends neither the walk nor the player's scan.
    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_in_a_circle_is_followed_once() {
        let root = folder("links");
        let music = root.join("music");
        put_song(&music.join("in/one.mp3"), "One", "A", "B");
        put_song(&root.join("elsewhere/two.mp3"), "Two", "A", "B");
        std::os::unix::fs::symlink(&music, music.join("in/up")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), music.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), music.join("broken")).unwrap();
        let files = scan(&[music], &root.join("shelf"));
        assert_eq!(titles(&files), ["One", "Two"]);
        assert_playable(&files);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A folder inside another, such as Downloads on its drive, is read once
    /// and lists each song once.
    #[test]
    fn a_folder_inside_another_lists_nothing_twice() {
        let root = folder("nested");
        put_song(&root.join("a.mp3"), "A", "A", "B");
        put_song(&root.join("Downloads/b.mp3"), "B", "A", "B");
        let folders = [root.join("Downloads"), root.clone()];
        let files = scan(&folders, &std::env::temp_dir().join("spotifast-no-shelf"));
        assert_eq!(titles(&files), ["A", "B"]);
        assert_eq!(files.player_folders(), std::slice::from_ref(&root));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_new_or_deleted_file_is_told_from_an_unchanged_folder() {
        let root = folder("changes");
        let shelf = std::env::temp_dir().join("spotifast-no-shelf");
        put_song(&root.join("one.mp3"), "One", "A", "B");
        let folders = [root.clone()];
        let first = scan(&folders, &shelf);
        let again = scan(&folders, &shelf);
        assert!(first.same_files(&again));
        assert_ne!(first.id(), again.id());

        put_song(&root.join("two.mp3"), "Two", "A", "B");
        let added = scan(&folders, &shelf);
        assert!(!first.same_files(&added));
        assert_eq!(added.len(), 2);

        std::fs::remove_file(root.join("one.mp3")).unwrap();
        assert_eq!(scan(&folders, &shelf).len(), 1);

        // A folder unplugged or deleted is no error, only empty.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(scan(&folders, &shelf).is_empty());
    }

    /// As Spotify lists them: the last to arrive first, and an album copied
    /// in one go in its own order.
    #[test]
    fn the_newest_files_are_listed_first() {
        let entries = [
            ("Old", "/m/z.mp3", "2024-01-01T00:00:00Z"),
            ("Second", "/m/album/02.mp3", "2026-12-23T10:00:00Z"),
            ("First", "/m/album/01.mp3", "2026-12-23T10:00:00Z"),
        ];
        let mut exact = HashMap::new();
        let mut songs = Vec::new();
        for (title, path, added) in entries {
            let uri = format!("spotify:local:A:B:{title}:60");
            songs.push(song(&uri, Some(added.into()), None).unwrap());
            exact.insert(uri, PathBuf::from(path));
        }
        let files = LocalFiles::listed(exact, LocalFileLookup::default(), songs);
        let songs = files.songs().iter();
        let titles: Vec<&str> = songs.map(|song| song.track.name.as_str()).collect();
        assert_eq!(titles, ["First", "Second", "Old"]);
        // A folder turned off takes its songs along.
        let album = files.within(&[PathBuf::from("/m/album")]);
        assert_eq!(album.len(), 2);
        assert_eq!(album.songs().len(), 2);
    }

    /// The next run lists the songs before the disk has been read, but only
    /// while the same folders are on.
    #[test]
    fn the_list_is_kept_for_the_next_run() {
        let root = folder("kept");
        put_song(&root.join("one.mp3"), "Um & Dois", "Zé", "B");
        let folders = [root.clone()];
        let files = scan(&folders, &root.join("shelf"));
        let text = files.encode(&folders).unwrap();
        let kept = LocalFiles::decode(&text, &folders).unwrap();
        assert_eq!(kept.songs(), files.songs());
        let uri = &files.songs()[0].track.uri;
        assert_eq!(kept.get(uri), files.get(uri));
        assert!(kept.same_files(&files));
        assert!(LocalFiles::decode(&text, &[]).is_none());
        // Another folder added or taken away loses only what lay in it.
        let more = [root.join("sub"), root.clone()];
        assert_eq!(LocalFiles::decode(&text, &more).unwrap().len(), 1);
        assert!(LocalFiles::decode(&text, &more[..1]).is_none());
        assert!(LocalFiles::decode("{", &folders).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// One file alone reads as the scan of its folder does.
    #[test]
    fn a_single_file_is_the_song_a_scan_finds() {
        let root = folder("single");
        let path = root.join("music/one.mp3");
        put_song(&path, "Um", "Zé", "B");
        let files = scan(&[root.join("music")], &root.join("shelf"));
        assert_eq!(LocalSong::read(&path).as_ref(), files.song_at(&path));
        assert_eq!(files.song_at(&path).unwrap().track.name, "Um");
        assert!(LocalSong::read(&root.join("gone.mp3")).is_none());
        let alone = LocalFiles::of(vec![(path.clone(), LocalSong::read(&path).unwrap())]);
        assert_playable(&alone);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An unplugged drive takes its songs out of the list, and not out of the
    /// one kept for later.
    #[test]
    fn a_drive_that_comes_back_is_still_known() {
        let root = folder("unplugged");
        let (music, usb) = (root.join("Music"), root.join("usb"));
        put_song(&music.join("one.mp3"), "One", "A", "B");
        put_song(&usb.join("two.mp3"), "Two", "A", "B");
        let folders = [music.clone(), usb.clone()];
        let shelf = root.join("shelf");
        let before = scan(&folders, &shelf);
        assert!(before.with_missing(&before, &folders).is_none());

        std::fs::rename(&usb, root.join("away")).unwrap();
        put_song(&music.join("three.mp3"), "Three", "A", "B");
        let now = scan(&folders, &shelf);
        assert_eq!(titles(&now), ["One", "Three"]);
        let kept = now.with_missing(&before, &folders).unwrap();
        assert_eq!(titles(&kept), ["One", "Three", "Two"]);
        assert_eq!(titles(&kept.here(&folders)), ["One", "Three"]);

        std::fs::rename(root.join("away"), &usb).unwrap();
        assert_eq!(titles(&kept.here(&folders)), ["One", "Three", "Two"]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The next run reads no file again that has not changed, also when all it
    /// has is the list of a version that kept no index.
    #[cfg(patched_librespot)]
    #[test]
    fn unchanged_files_are_read_once_across_runs() {
        let root = folder("index");
        let music = root.join("music");
        let folders = [music.clone()];
        let (index, list) = (root.join("index.json"), root.join("list.json"));
        // Not songs at all: only what was kept can tell their names.
        for name in ["same", "changed"] {
            std::fs::create_dir_all(&music).unwrap();
            std::fs::write(music.join(format!("{name}.mp3")), b"unreadable").unwrap();
        }
        let songs = ["same", "changed"].map(|name| {
            let path = music.join(format!("{name}.mp3"));
            (format!("spotify:local:A:B:{name}:60"), path)
        });
        let old = LocalFiles::from(HashMap::from(songs));
        std::fs::write(&list, old.encode(&folders).unwrap()).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(music.join("changed.mp3"))
            .unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(9))
            .unwrap();

        index::recall(&index, &list);
        assert_eq!(titles(&scan(&folders, &root.join("shelf"))), ["same"]);

        // The index kept now knows both, and that one is no song.
        let kept: serde_json::Value = serde_json::from_str(&index::encode().unwrap()).unwrap();
        let entry = |name: &str| {
            let path = music.join(name);
            let files = kept["files"].as_array().unwrap().iter();
            let mut files = files.filter(|file| file["path"] == path.to_str().unwrap());
            files.next().unwrap().clone()
        };
        assert_eq!(entry("same.mp3")["uri"], "spotify:local:A:B:same:60");
        assert_eq!(entry("same.mp3")["len"], 10);
        assert!(entry("changed.mp3")["uri"].is_null());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A WAV of a second of near silence, with a title in its tags.
    fn wav(title: &str) -> Vec<u8> {
        let mut info = b"INFOINAM".to_vec();
        let text = [title.as_bytes(), &[0]].concat();
        info.extend((text.len() as u32).to_le_bytes());
        info.extend(&text);
        info.resize(info.len().next_multiple_of(2), 0);
        let data = [1u8, 0].repeat(44_100 * 2);
        let mut body = b"WAVEfmt ".to_vec();
        body.extend(16u32.to_le_bytes());
        body.extend([1u8, 0, 2, 0]);
        body.extend(44_100u32.to_le_bytes());
        body.extend((44_100u32 * 4).to_le_bytes());
        body.extend([4u8, 0, 16, 0]);
        for (name, chunk) in [(b"LIST", &info), (b"data", &data)] {
            body.extend(name);
            body.extend((chunk.len() as u32).to_le_bytes());
            body.extend(chunk);
        }
        let mut file = b"RIFF".to_vec();
        file.extend((body.len() as u32).to_le_bytes());
        file.extend(body);
        file
    }

    /// With librespot patched, a WAV is a song like any other. Without, it is
    /// left out, and hides nothing. A video never lists.
    #[test]
    fn a_wav_is_listed_only_if_it_plays() {
        let root = folder("wav");
        put_song(&root.join("music/one.mp3"), "One", "A", "B");
        std::fs::write(root.join("music/two.WAV"), wav("Dois")).unwrap();
        std::fs::write(root.join("music/clip.mp4"), b"\0\0\0\x08ftyp").unwrap();
        let files = scan(&[root.join("music")], &root.join("shelf"));
        assert_playable(&files);
        if cfg!(patched_librespot) {
            assert_eq!(titles(&files), ["Dois", "One"]);
            let song = files.songs().iter().find(|song| song.track.name == "Dois");
            assert!(play(&files, &song.unwrap().track.uri) > 80_000);
        } else {
            assert_eq!(titles(&files), ["One"]);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Plays `uri` through librespot's player, given what a scan of the
    /// folders gave it, and returns how many samples reached the output.
    fn play(files: &LocalFiles, uri: &str) -> usize {
        use librespot_playback::audio_backend::{Sink, SinkResult};
        use librespot_playback::player::{Player, PlayerEvent};
        use librespot_playback::{convert::Converter, decoder::AudioPacket};
        use std::sync::{Arc, atomic::AtomicUsize};

        struct Counter(Arc<AtomicUsize>);
        impl Sink for Counter {
            fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
                if let AudioPacket::Samples(samples) = packet {
                    self.0.fetch_add(samples.len(), Ordering::Relaxed);
                }
                Ok(())
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let written = Arc::new(AtomicUsize::new(0));
            let counter = Counter(Arc::clone(&written));
            let player = Player::new(
                librespot_playback::config::PlayerConfig {
                    local_file_directories: files.player_folders().to_vec(),
                    ..Default::default()
                },
                librespot_core::Session::new(Default::default(), None),
                Box::new(librespot_playback::mixer::NoOpVolume),
                move || Box::new(counter),
            );
            let mut events = player.get_player_event_channel();
            player.load(librespot_core::SpotifyUri::from_uri(uri).unwrap(), true, 0);
            let end = async {
                while let Some(event) = events.recv().await {
                    match event {
                        PlayerEvent::EndOfTrack { .. } | PlayerEvent::Unavailable { .. } => break,
                        _ => {}
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(20), end)
                .await
                .expect("the song neither ended nor failed");
            written.load(Ordering::Relaxed)
        })
    }

    /// Every song on a drive with a folder that does not open plays, the
    /// loose ones beside that folder too.
    #[test]
    fn songs_beside_a_folder_that_does_not_open_play() {
        let root = folder("plays");
        let drive = root.join("drive");
        put_song(&drive.join("Album/in.mp3"), "Inside", "Ana", "Rio");
        put_song(&drive.join("loose.mp3"), "Loose", "Ana", "Rio");
        // Passed over by its name, as the tests may run as a user who can open
        // any folder.
        std::fs::create_dir_all(drive.join("System Volume Information")).unwrap();
        let files = scan(&[drive], &root.join("shelf"));
        assert_eq!(titles(&files), ["Inside", "Loose"]);
        for song in files.songs() {
            assert!(play(&files, &song.track.uri) > 0, "{}", song.track.name);
        }
        assert_eq!(play(&files, "spotify:local:No:Such:Song:9"), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A song plays while a scan is stuck on a slow drive, here a pipe that
    /// opens only once something writes to it.
    #[test]
    #[cfg(all(unix, patched_librespot))]
    fn a_song_plays_during_a_scan() {
        let root = folder("during");
        put_song(&root.join("found/one.mp3"), "Meanwhile", "Ana", "Rio");
        let found = scan(&[root.join("found")], &root.join("shelf"));
        let pipe = root.join("slow/stuck.mp3");
        std::fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let slow = root.join("slow");
        let scan = std::thread::spawn(move || create_local_file_lookup(&[slow]).len());
        std::thread::sleep(Duration::from_millis(200));
        let played = play(&found, &found.songs()[0].track.uri);
        assert!(!scan.is_finished());
        drop(std::fs::OpenOptions::new().write(true).open(&pipe).unwrap());
        assert_eq!(scan.join().unwrap(), 0);
        assert!(played > 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
