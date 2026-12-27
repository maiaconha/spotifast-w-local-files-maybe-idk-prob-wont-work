//! The Local Files page: every song in the folders chosen in Settings.

use std::sync::Arc;

use egui::{CornerRadius, Rect, Vec2};

use super::collection::{
    Actions, Table, ViewOptions, actions_row, cached_table_items, disabled_actions_row, page_sort,
    prepare_table_view, songs_and_duration, table, total_duration, view_indices,
};
use super::widgets;
use crate::api::models::PlayableItem;
use crate::app::App;
use crate::i18n::gettext;
use crate::local_files::{LOCAL_FILES_URI, LocalFiles};
use crate::model::{Action, Adder, Page, RowContext, TableItem};
use crate::theme::{self, Icon};

/// The files' table rows. The name's slot holds the file's own date, which
/// this page lists in place of who added a song.
fn rows(files: &LocalFiles) -> Vec<TableItem> {
    files
        .songs()
        .iter()
        .map(|song| {
            (
                PlayableItem::Track(song.track.clone()),
                song.added_at.clone(),
                song.file_date.clone().map(|name| Adder { id: None, name }),
            )
        })
        .collect()
}

/// The songs' URIs in the order the page lists them.
pub(crate) fn order(app: &App) -> Vec<String> {
    let Some(files) = &app.local_files else {
        return Vec::new();
    };
    let items = rows(files);
    let sort = page_sort(app, &Page::LocalFiles);
    view_indices(&items, &app.play_counts, "", sort)
        .into_iter()
        .map(|index| items[index].0.uri().to_string())
        .collect()
}

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let files = app.local_files.clone().unwrap_or_default();
    let items = cached_table_items(app, Page::LocalFiles, 0, files.id(), 0, || rows(&files));
    let title = gettext(locale, "Local Files");
    ui.add_space(44.0);
    let size = if ui.available_width() > 720.0 {
        72.0
    } else {
        44.0
    };
    theme::text(ui, title.as_ref(), theme::bold(size), palette.text);
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let about = gettext(locale, "Files from your computer");
        theme::text(ui, about, theme::medium(13.5), palette.text);
        if !items.is_empty() {
            let count = songs_and_duration(locale, items.len() as u32, total_duration(&items));
            theme::text(ui, "•", theme::regular(13.5), palette.secondary);
            theme::text(ui, count, theme::regular(13.5), palette.secondary);
        }
    });
    ui.add_space(24.0);

    if items.is_empty() {
        no_songs(app, ui);
        return;
    }
    let filter_id = egui::Id::unique("local-files-filter");
    let mut filter = ui
        .data(|data| data.get_temp::<String>(filter_id))
        .unwrap_or_default();
    let needle = filter.trim().to_lowercase();
    let options = ViewOptions {
        needle: &needle,
        sort: page_sort(app, &Page::LocalFiles),
        plays_shown_rows: true,
    };
    let view = prepare_table_view(ui, app, &Page::LocalFiles, &items, options, files.id());
    let shown = view.view_uris.clone();
    let actions = Actions {
        play_uri: Some(LOCAL_FILES_URI.into()),
        view: shown.clone(),
        saved: None,
        saved_icons: (Icon::Heart, Icon::HeartFilled),
        saved_tooltips: Default::default(),
        owned_playlist: None,
        reload: None,
        name: &title,
        save_radio: None,
        plays_shown_rows: true,
    };
    if app.network_reachable {
        actions_row(app, ui, actions, Some(&mut filter));
    } else {
        disabled_actions_row(app, ui, actions, Some(&mut filter));
    }
    ui.data_mut(|data| data.insert_temp(filter_id, filter.clone()));
    table(
        app,
        ui,
        Table {
            items: &items,
            row_offset: 0,
            pagination: None,
            context: RowContext::View {
                uris: shown.unwrap_or_else(|| Arc::from(Vec::new())),
                context_uri: LOCAL_FILES_URI.into(),
                editable_playlist: None,
            },
            editable_playlist_name: None,
            show_album: true,
            show_cover: true,
            show_added: true,
            show_added_by: false,
            show_plays: false,
            page: Page::LocalFiles,
            loading: false,
            error: None,
            can_load_more: false,
            filter: &filter,
            items_revision: files.id(),
            plays_shown_rows: true,
        },
    );
}

/// Why the page lists nothing, and the way to where that changes.
fn no_songs(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let none_chosen = app.local_sources().is_empty();
    if !none_chosen && app.local_scan.pending() {
        widgets::loading_row(ui, &palette, locale);
        return;
    }
    widgets::empty_state(
        ui,
        &palette,
        Icon::Folder,
        &gettext(locale, "No songs in your local files yet"),
        &if none_chosen {
            gettext(
                locale,
                "Choose the folders to look in, in Settings under Library preferences.",
            )
        } else {
            gettext(
                locale,
                "Your folders hold no MP3, WAV, M4A or FLAC files. Add another in Settings.",
            )
        },
    );
    ui.vertical_centered(|ui| {
        if theme::pill_button(ui, &palette, &gettext(locale, "Settings"), false).clicked() {
            app.actions.push(Action::Open(Page::Settings));
        }
    });
}

/// The Local Files tile: a green folder on navy, as in Spotify's own app.
pub(super) fn cover(ui: &egui::Ui, app: &App, rect: Rect, radius: f32) {
    let navy = egui::Color32::from_rgb(0x1e, 0x32, 0x64);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius as u8), navy);
    let size = rect.width() * 0.46;
    // The accent of a light theme is too dark on the navy.
    let green = if app.palette.dark {
        app.palette.accent
    } else {
        egui::Color32::from_rgb(0x1e, 0xd7, 0x60)
    };
    Icon::Folder
        .image(green, size)
        .paint_at(ui, Rect::from_center_size(rect.center(), Vec2::splat(size)));
}
