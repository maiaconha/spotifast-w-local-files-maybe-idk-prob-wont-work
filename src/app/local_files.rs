//! Local Files: which folders are read and when, and playing their songs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{App, AssumedContext, Target, cap_uris, cap_uris_around, engine_config};
use crate::api::PlayRequest;
use crate::api::models::PlayableItem;
use crate::backend::{Command, LocalPlayback};
use crate::i18n::gettext;
use crate::local_files::{LOCAL_FILES_URI, LocalFiles, LocalSong, StandardFolders, is_local};
use crate::model::Page;
use crate::player::EngineConfig;
use crate::settings::LocalFilesSettings;
use crate::util;

/// The folders are read again at most this often, while Local Files is open
/// and when the window comes back.
const RESCAN: Duration = Duration::from_secs(30);
/// And only after resting this many times as long as the last scan took: a
/// whole drive is slow to walk.
const RESCAN_REST: u32 = 20;
/// But not longer than this: the first walk of a drive takes far longer than
/// the next, which finds its folders in memory. It still keeps a processor
/// core busy for minutes, so it is not to come back all the time.
const RESCAN_LONGEST: Duration = Duration::from_secs(60 * 60);
/// How long the first scan leaves a starting player alone. Both read the
/// folders under one lock, and the player is wanted first.
const PLAYER_START: Duration = Duration::from_secs(10);
/// The most local files handed to the player at once. It holds them in
/// memory, with no request to Spotify that a longer list would slow.
const MAX_LOCAL_URIS: usize = 10_000;

/// When the folders were read and are to be read again.
pub struct LocalScan {
    /// Since when the folders in use have been chosen.
    chosen: Instant,
    /// Whether to read them without waiting for a starting player.
    now: bool,
    /// When the scan going on began.
    running: Option<Instant>,
    /// When the last one ended, and how long it took.
    finished: Option<(Instant, Duration)>,
    /// The window came back since.
    came_back: bool,
    /// The player has not read what the first scan found.
    player_due: bool,
}

impl Default for LocalScan {
    fn default() -> Self {
        Self {
            chosen: Instant::now(),
            now: false,
            running: None,
            finished: None,
            came_back: false,
            player_due: false,
        }
    }
}

impl LocalScan {
    /// Whether the folders have not been read to the end yet.
    pub fn pending(&self) -> bool {
        self.finished.is_none()
    }

    /// How long until a scan may start: `None` while there is no reason to.
    fn wait(&self, watching: bool, player_starting: bool) -> Option<Duration> {
        if self.running.is_some() {
            return None;
        }
        let Some((ended, took)) = self.finished else {
            return Some(if self.now || !player_starting {
                Duration::ZERO
            } else {
                PLAYER_START.saturating_sub(self.chosen.elapsed())
            });
        };
        let rest = took
            .saturating_mul(RESCAN_REST)
            .clamp(RESCAN, RESCAN_LONGEST);
        (watching || self.came_back).then(|| rest.saturating_sub(ended.elapsed()))
    }
}

/// A patched librespot (`contrib/librespot`) looks for a file when it is
/// played, among all that are found by then. As it is, it reads its folders
/// itself when it starts and does nothing before it is done, which on a whole
/// drive can take hours, and starts again for every new file.
const PLAYER_FINDS_FILES: bool = cfg!(patched_librespot);

impl App {
    /// The folders local files are read from now.
    pub fn local_sources(&self) -> Vec<PathBuf> {
        self.settings.local_files.sources(&self.standard_folders)
    }

    /// Lists what the last run found, until the folders have been read.
    pub(super) fn start_local_files(&mut self) {
        let sources = self.local_sources();
        if !sources.is_empty() {
            self.backend.send(Command::LoadLocalFiles(sources));
        }
    }

    /// Changes which folders are read. Songs from a folder turned off leave
    /// at once; those of a folder turned on join as they are found.
    pub(crate) fn change_local_files(&mut self, change: impl FnOnce(&mut LocalFilesSettings)) {
        let before = self.local_sources();
        change(&mut self.settings.local_files);
        self.mark_settings_dirty();
        let sources = self.local_sources();
        if sources == before {
            return;
        }
        self.local_files = self
            .local_files
            .take()
            .filter(|_| !sources.is_empty())
            .map(|files| Arc::new(files.within(&sources)));
        self.local_scan = LocalScan {
            now: true,
            ..LocalScan::default()
        };
        self.scan_local_files(sources);
    }

    /// An empty list of folders ends a scan still going on.
    fn scan_local_files(&mut self, sources: Vec<PathBuf>) {
        self.local_scan.running = Some(Instant::now());
        self.local_scan.came_back = false;
        self.backend.send(Command::ScanLocalFiles(sources));
    }

    pub(super) fn local_files_found(
        &mut self,
        folders: &[PathBuf],
        files: Arc<LocalFiles>,
        finished: bool,
    ) {
        // A scan of folders since changed says nothing now.
        if self.local_sources() != folders {
            return;
        }
        if !finished {
            // Half a scan adds to the list, and never takes songs from it.
            match &self.local_files {
                Some(shown) => {
                    if let Some(joined) = shown.joined(&files) {
                        self.local_files = Some(Arc::new(joined));
                    }
                }
                None if !files.is_empty() => self.local_files = Some(files),
                None => {}
            }
            return;
        }
        let first = self.local_scan.finished.is_none();
        let took = self
            .local_scan
            .running
            .take()
            .map_or(Duration::ZERO, |began| began.elapsed());
        self.local_scan.finished = Some((Instant::now(), took));
        let unchanged = self
            .local_files
            .as_ref()
            .is_some_and(|shown| shown.same_files(&files));
        if !unchanged {
            self.local_files = Some(files);
        }
        self.local_scan.player_due |= first;
    }

    /// Reads the folders again when it is time, and has the player read
    /// them after the first scan, once nothing plays.
    pub(super) fn tick_local_files(&mut self, ctx: &egui::Context) {
        if self.offline {
            return;
        }
        let sources = self.local_sources();
        if !sources.is_empty() {
            let watching =
                *self.page() == Page::LocalFiles && self.window_focused && !self.window_hidden;
            let player_starting = self.settings.playback_authorized
                && !matches!(
                    self.local_playback,
                    LocalPlayback::Ready { .. } | LocalPlayback::Failed(_)
                );
            match self.local_scan.wait(watching, player_starting) {
                Some(wait) if wait.is_zero() => self.scan_local_files(sources),
                Some(wait) => ctx.request_repaint_after(wait),
                None => {}
            }
        }
        if PLAYER_FINDS_FILES {
            self.local_scan.player_due = false;
        }
        if self.local_scan.player_due && self.local_ready {
            let current = self.local_files.clone().unwrap_or_default();
            if current.same_player(&self.player_local_files) {
                self.local_scan.player_due = false;
            } else if self.local.connected
                && !self.local.is_active()
                && self.queued_play.is_none()
                && self.network_reachable
            {
                self.reload_player_local_files();
            }
        }
    }

    /// The player's settings now, with the folders it is to read.
    pub(super) fn next_engine_config(&mut self) -> EngineConfig {
        self.player_local_files = self.local_files.clone().unwrap_or_default();
        self.local_scan.player_due = false;
        let local_files = if PLAYER_FINDS_FILES {
            Vec::new()
        } else {
            self.player_local_files.player_folders().to_vec()
        };
        EngineConfig {
            local_files,
            ..engine_config(
                &self.dirs,
                &self.settings,
                self.applied_proxy.clone(),
                Arc::clone(&self.winamp.tap),
                Arc::clone(&self.winamp.eq),
            )
        }
    }

    /// The player reads its folders only when it starts, so for files new
    /// since then it starts again. Whatever plays stops.
    fn reload_player_local_files(&mut self) {
        let config = self.next_engine_config();
        self.player_reloading = true;
        self.local.connected = false;
        self.backend.send(Command::ReloadLocalFiles(config));
    }

    /// Whether the player knows the file that `uri` plays from here.
    pub(super) fn player_has(&self, uri: &str) -> bool {
        let file = self.local_file(uri);
        file.is_some() && (PLAYER_FINDS_FILES || self.player_local_files.get(uri) == file)
    }

    /// Whether `request` asks for a file that is here but that the player
    /// has not read, a new one or one from a folder just turned on.
    fn player_lacks(&self, request: &PlayRequest) -> bool {
        let Some(files) = &self.local_files else {
            return false;
        };
        if PLAYER_FINDS_FILES
            || files.player_folders().is_empty()
            || files.same_player(&self.player_local_files)
        {
            return false;
        }
        let lacks =
            |uri: &str| is_local(uri) && self.local_file(uri).is_some() && !self.player_has(uri);
        request.offset_uri.as_deref().is_some_and(lacks)
            || request.uris.iter().any(|uri| lacks(uri))
            || request
                .context_uri
                .as_deref()
                .and_then(|uri| uri.strip_prefix("spotify:playlist:"))
                .and_then(|id| self.playlist_pages.get(id))
                .is_some_and(|page| {
                    page.items
                        .items
                        .iter()
                        .filter_map(|row| row.playable())
                        .any(|item| lacks(item.uri()))
                })
    }

    /// Holds `request` for this computer's player while that reads new local
    /// files. Returns whether it is held.
    pub(super) fn wait_for_local_files(&mut self, request: &PlayRequest) -> bool {
        if self.target() != Target::Local {
            return false;
        }
        if !self.player_reloading {
            if !self.local.connected || !self.player_lacks(request) {
                return false;
            }
            self.reload_player_local_files();
        }
        self.queued_play = Some(request.clone());
        true
    }

    /// Shows a local file at once when it is started: its list may be
    /// gone, but what it is called is in its URI.
    pub(super) fn cache_local_track(&mut self, uri: &str) {
        let Some(id) = util::uri_id(uri).map(str::to_owned) else {
            return;
        };
        if !is_local(uri)
            || self
                .track_cache
                .get(&id)
                .is_some_and(|cached| cached.answers_to(uri))
        {
            return;
        }
        let parsed = librespot_core::SpotifyUri::from_uri(uri).ok();
        if let Some(PlayableItem::Track(track)) =
            parsed.and_then(|parsed| crate::session_reads::local_track(&parsed, uri.to_owned()))
        {
            self.track_used.insert(id.clone(), Instant::now());
            self.track_cache.insert(id, track);
        }
    }

    /// Plays Local Files as the page lists it. librespot has no such
    /// context, so the player gets the songs.
    pub(super) fn play_local_files(&mut self, request: PlayRequest, shuffle_first: bool) {
        let mut uris = crate::ui::local_files::order(self);
        // Resumed before the folders have been read, only the song is known.
        if let Some(uri) = &request.offset_uri
            && !uris.contains(uri)
        {
            uris = vec![uri.clone()];
        }
        if uris.is_empty() {
            self.clear_play_pending();
            self.toast(gettext(self.locale, "No songs in your local files yet"));
            return;
        }
        let chosen = request
            .offset_uri
            .as_ref()
            .and_then(|uri| uris.iter().position(|held| held == uri))
            .or(request.offset_position.map(|index| index as usize));
        let (uris, index) = match chosen {
            Some(index) => cap_uris(&uris, index as u32, MAX_LOCAL_URIS),
            None if shuffle_first || self.shuffle_wanted => cap_uris_around(
                &uris,
                rand::random_range(0..uris.len()) as u32,
                MAX_LOCAL_URIS,
            ),
            None => cap_uris(&uris, 0, MAX_LOCAL_URIS),
        };
        let mut play = PlayRequest::tracks(uris).starting_at_index(index);
        play.position_ms = request.position_ms;
        self.play_request(play, shuffle_first);
        self.plays_from(LOCAL_FILES_URI.into());
    }

    /// Shows a list of songs as played from the context it came from, which
    /// the player does not report. Nothing to show when the play was refused.
    pub(super) fn plays_from(&mut self, context_uri: String) {
        if self.assumed_context.is_none() {
            return;
        }
        self.note_recent_context(&context_uri);
        self.assumed_context = Some(AssumedContext {
            uri: context_uri,
            shuffle: self.shuffle_wanted.then_some(true),
            at: Instant::now(),
        });
    }

    /// Shows the file `uri` plays from in the file manager.
    pub(super) fn show_local_file(&mut self, uri: &str) {
        if let Some(file) = self.local_file(uri).map(Path::to_path_buf) {
            self.backend.send(Command::ShowFile(file));
        }
    }

    /// Reads files dropped on a playlist, which then takes their songs.
    pub(super) fn insert_files(&mut self, playlist_id: String, position: u32, files: Vec<PathBuf>) {
        self.backend.send(Command::ReadDroppedFiles {
            playlist_id,
            position,
            files,
            known: self.local_files.clone(),
        });
    }

    /// Puts the songs of dropped files into the playlist. Spotify keeps only
    /// what a song is called, so a file from outside the local files folders
    /// brings its folder along, or it would never play.
    pub(super) fn dropped_files_read(
        &mut self,
        playlist_id: String,
        position: u32,
        songs: Vec<(PathBuf, LocalSong)>,
        unread: usize,
    ) {
        if unread > 0 {
            self.toast_error(gettext(
                self.locale,
                "Only MP3, WAV, M4A and FLAC files can be added",
            ));
        }
        let editable = self
            .playlist_pages
            .get(&playlist_id)
            .and_then(|page| page.playlist.get())
            .is_some_and(|playlist| self.can_edit_playlist(playlist));
        if songs.is_empty() || !editable {
            return;
        }
        let sources = self.local_sources();
        let mut outside: Vec<PathBuf> = Vec::new();
        for folder in songs.iter().filter_map(|(path, _)| path.parent()) {
            let read = sources.iter().chain(&outside);
            if !read.into_iter().any(|source| folder.starts_with(source)) {
                outside.push(folder.to_path_buf());
            }
        }
        if !outside.is_empty() {
            let standard = self.standard_folders.clone();
            self.change_local_files(|settings| {
                for folder in &outside {
                    settings.add(folder, &standard);
                }
            });
            for folder in outside {
                self.toast(
                    // Translators: {folder} is the path of a folder now read for local files.
                    gettext(self.locale, "{folder} was added to your local files")
                        .replace("{folder}", &folder.display().to_string()),
                );
            }
        }
        let items = songs
            .iter()
            .map(|(_, song)| PlayableItem::Track(song.track.clone()))
            .collect();
        // Listed now, so that they play before the folders are read again.
        let dropped = LocalFiles::of(songs);
        let joined = match &self.local_files {
            Some(files) => files.joined(&dropped),
            None => Some(dropped),
        };
        if let Some(joined) = joined {
            self.local_files = Some(Arc::new(joined));
            self.local_scan.came_back = true;
        }
        self.apply_insert(playlist_id, position, items);
    }

    /// Says where files can be dropped, when these were dropped elsewhere.
    pub(crate) fn refuse_dropped_files(&mut self, songs: bool) {
        self.toast(if songs {
            gettext(
                self.locale,
                "Drop files between the songs of a playlist you can edit, with no filter or sorting",
            )
        } else {
            gettext(self.locale, "Only MP3, WAV, M4A and FLAC files can be added")
        });
    }

    /// Says why a local file does not start on the player it was sent to.
    pub(super) fn refuse_local_file(&mut self) {
        self.queue_start_pending = None;
        self.queued_play = None;
        self.clear_play_pending();
        self.assumed_context = None;
        self.intent_track = None;
        self.toast(if self.targets_own_soloist() {
            gettext(
                self.locale,
                "Soloist can't play local files. Choose Spotifast's own player in Settings",
            )
        } else {
            gettext(
                self.locale,
                "Local files play only on this computer. Choose it in the device list",
            )
        });
    }

    /// The window came back: files may have been added meanwhile.
    pub(super) fn local_files_may_have_changed(&mut self) {
        self.local_scan.came_back = true;
    }

    /// The most songs of the list `context_uri` stands for to hand over.
    pub(super) fn play_cap(context_uri: &str) -> usize {
        if context_uri == LOCAL_FILES_URI {
            MAX_LOCAL_URIS
        } else {
            super::MAX_PLAYED_URIS
        }
    }

    pub(crate) fn find_standard_folders(&mut self) {
        self.standard_folders = StandardFolders::find();
        // A folder with a switch of its own needs no second one.
        self.settings.local_files.adopt(&self.standard_folders);
    }
}

/// `request` for a player that has no local files: those in its list are
/// left out. `None` when it is a local file that is to start.
pub(super) fn without_local_files(mut request: PlayRequest) -> Option<PlayRequest> {
    if request.offset_uri.as_deref().is_some_and(is_local) {
        return None;
    }
    if !request.uris.iter().any(|uri| is_local(uri)) {
        return Some(request);
    }
    let start = request.offset_position.unwrap_or(0) as usize;
    if request.uris.get(start).is_some_and(|uri| is_local(uri)) {
        return None;
    }
    let before = request
        .uris
        .iter()
        .take(start)
        .filter(|uri| !is_local(uri))
        .count();
    request.offset_position = request.offset_position.map(|_| before as u32);
    request.uris.retain(|uri| !is_local(uri));
    Some(request)
}

/// The file `uri` plays from in `files`.
pub(super) fn file_of<'a>(files: Option<&'a Arc<LocalFiles>>, uri: &str) -> Option<&'a Path> {
    if !is_local(uri) {
        return None;
    }
    files?.get(uri)
}
