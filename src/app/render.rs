//! Present the sidebar and its hyperlink overlays as one terminal update.

use std::io::{self, Write};

use crossterm::{
    cursor::MoveTo,
    execute, queue,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::clipboard;
use crate::git::{self, GitData};
use crate::state::{AppState, HyperlinkOverlay};
use crate::tmux;
use crate::ui;

/// Keep Ratatui's internal flushes and the subsequent OSC 8 writes in one frame.
///
/// Always attempt to end synchronization on draw errors. Prefer reporting the
/// original error if the final flush also fails.
fn synchronized_frame<W: Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    draw: impl FnOnce(&mut Terminal<CrosstermBackend<W>>) -> io::Result<()>,
) -> io::Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let result = draw(terminal);
    let finish = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    result.and(finish)
}

/// Present one visual update, then deliver any pending clipboard request separately.
pub(super) fn render_frame(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
) -> io::Result<()> {
    synchronized_frame(terminal, |terminal| {
        terminal.draw(|frame| ui::draw(frame, state))?;
        write_hyperlink_overlays(terminal.backend_mut(), &state.layout.hyperlink_overlays)
    })?;

    // Flush any pending OSC 52 clipboard payload (set by notices copy).
    // On I/O failure, restore the payload and propagate the error so the
    // user's copy request survives a transient backend hiccup instead of
    // silently disappearing.
    if let Some(payload) = state.pending_osc52_copy.take() {
        let seq = clipboard::osc52_sequence(&payload);
        let write_result = {
            let backend = terminal.backend_mut();
            backend
                .write_all(seq.as_bytes())
                .and_then(|_| backend.flush())
        };
        if let Err(err) = write_result {
            state.pending_osc52_copy = Some(payload);
            return Err(err);
        }
    }

    Ok(())
}

pub(super) fn refresh_git_for_focused_pane(state: &mut AppState) {
    refresh_git_for_focused_pane_with(
        state.focus_state.focused_pane_id.clone(),
        tmux::get_pane_path,
        git::fetch_git_data,
        |data| state.apply_git_data(data),
    );
}

pub(super) fn refresh_git_for_focused_pane_with<FGetPath, FFetchGit, FApply>(
    focused_pane_id: Option<String>,
    get_pane_path: FGetPath,
    mut fetch_git_data: FFetchGit,
    mut apply_git_data: FApply,
) where
    FGetPath: Fn(&str) -> Option<String>,
    FFetchGit: FnMut(&str) -> GitData,
    FApply: FnMut(GitData),
{
    if let Some(pane_id) = focused_pane_id
        && let Some(path) = get_pane_path(&pane_id)
    {
        apply_git_data(fetch_git_data(&path));
    }
}

/// Queue OSC 8 links over the rendered PR text; the frame boundary flushes them.
fn write_hyperlink_overlays(
    backend: &mut impl Write,
    overlays: &[HyperlinkOverlay],
) -> io::Result<()> {
    for overlay in overlays {
        queue!(backend, MoveTo(overlay.x, overlay.y))?;
        // OSC 8: open hyperlink
        write!(backend, "\x1b]8;;{}\x1b\\", overlay.url)?;
        // Re-write the text so the terminal associates these cells with the link
        write!(backend, "{}", overlay.text)?;
        // OSC 8: close hyperlink
        write!(backend, "\x1b]8;;\x1b\\")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{TerminalOptions, Viewport, layout::Rect};

    /// Capture terminal commands without depending on the test runner's tty size.
    fn recording_terminal(output: &mut Vec<u8>) -> Terminal<CrosstermBackend<&mut Vec<u8>>> {
        Terminal::with_options(
            CrosstermBackend::new(output),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 20, 4)),
            },
        )
        .unwrap()
    }

    /// Even an intermediate flush must leave the link inside the same update.
    #[test]
    fn synchronized_frame_includes_hyperlinks() {
        let mut output = Vec::new();
        let mut terminal = recording_terminal(&mut output);
        synchronized_frame(&mut terminal, |terminal| {
            let backend = terminal.backend_mut();
            backend.write_all(b"cells")?;
            backend.flush()?;
            write_hyperlink_overlays(
                backend,
                &[HyperlinkOverlay {
                    x: 2,
                    y: 1,
                    text: "#1".into(),
                    url: "https://example.org".into(),
                }],
            )
        })
        .unwrap();
        drop(terminal);
        assert_eq!(output, b"\x1b[?2026hcells\x1b[2;3H\x1b]8;;https://example.org\x1b\\#1\x1b]8;;\x1b\\\x1b[?2026l");
    }

    /// A failed draw must not leave the pane waiting for the end marker.
    #[test]
    fn synchronized_frame_closes_after_draw_error() {
        let mut output = Vec::new();
        let mut terminal = recording_terminal(&mut output);
        let error = synchronized_frame(&mut terminal, |_| Err(io::Error::other("draw failed")))
            .unwrap_err();
        drop(terminal);
        assert_eq!(error.to_string(), "draw failed");
        assert_eq!(output, b"\x1b[?2026h\x1b[?2026l");
    }

    #[test]
    fn test_refresh_git_for_focused_pane_with_fetches_and_applies_git_data() {
        let mut fetched_path = None;
        let mut applied = None;

        refresh_git_for_focused_pane_with(
            Some("%1".into()),
            |pane_id| {
                assert_eq!(pane_id, "%1");
                Some("/tmp/project".into())
            },
            |path| {
                fetched_path = Some(path.to_string());
                GitData {
                    branch: "main".into(),
                    ..GitData::default()
                }
            },
            |data| applied = Some(data),
        );

        assert_eq!(fetched_path.as_deref(), Some("/tmp/project"));
        assert_eq!(applied.map(|data| data.branch), Some("main".into()));
    }

    #[test]
    fn test_refresh_git_for_focused_pane_with_skips_when_no_path() {
        let mut fetch_called = false;
        let mut applied = false;

        refresh_git_for_focused_pane_with(
            Some("%1".into()),
            |_pane_id| None,
            |_path| {
                fetch_called = true;
                GitData::default()
            },
            |_data| applied = true,
        );

        assert!(!fetch_called);
        assert!(!applied);
    }
}
