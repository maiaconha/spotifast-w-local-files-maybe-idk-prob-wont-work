//! Files dragged over the window from the file manager.

use std::path::PathBuf;

use egui::{Context, Pos2};

use crate::local_files::is_audio;

/// Songs held over the window, or dropped on it this frame.
pub struct FileDrag {
    pub pos: Pos2,
    /// The songs dropped; empty while they are only held.
    pub dropped: Vec<PathBuf>,
}

/// The song files being dragged over the window, and where they are.
pub fn songs(ctx: &Context) -> Option<FileDrag> {
    let (held, dropped) = ctx.input(|input| {
        let held = input.raw.hovered_files.iter();
        let dropped = input.raw.dropped_files.iter();
        (
            held.filter_map(|file| file.path.as_deref()).any(is_audio),
            dropped
                .map(|file| file.path().to_path_buf())
                .filter(|path| is_audio(path))
                .collect::<Vec<_>>(),
        )
    });
    if !held && dropped.is_empty() {
        return None;
    }
    if held {
        // The window hears nothing of the pointer until the files are dropped.
        ctx.request_repaint();
    }
    Some(FileDrag {
        pos: pointer(ctx)?,
        dropped,
    })
}

/// Where the pointer is. While another program drags a file, Windows sends
/// the window no pointer moves, so it is asked instead.
#[cfg(windows)]
fn pointer(ctx: &Context) -> Option<Pos2> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return ctx.pointer_latest_pos();
    }
    let window = ctx.input(|input| input.viewport().inner_rect)?;
    let screen = egui::pos2(point.x as f32, point.y as f32) / ctx.pixels_per_point();
    Some((screen - window.min).to_pos2())
}

#[cfg(not(windows))]
fn pointer(ctx: &Context) -> Option<Pos2> {
    ctx.pointer_latest_pos()
}
