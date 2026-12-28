use crate::{Capabilities, PaneInfo, SplitDirection, TerminalBackend};
use anyhow::{Result, bail};
use std::path::Path;

pub struct GenericBackend;

impl TerminalBackend for GenericBackend {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_list: false,
            can_spawn: false,
            can_read: false,
            can_send: false,
            can_focus: false,
            can_kill: false,
        }
    }

    fn self_pane_id(&self) -> Option<String> {
        None
    }

    fn list_panes(&self) -> Result<Vec<PaneInfo>> {
        Ok(Vec::new())
    }

    fn get_text(&self, _pane_id: &str, _start_line: Option<i32>, _escapes: bool) -> Result<String> {
        bail!("generic shell has no pane get-text IPC")
    }

    fn send_text(&self, _pane_id: &str, _text: &str) -> Result<()> {
        bail!("generic shell has no pane send-text IPC")
    }

    fn spawn_tab(&self, _cwd: &Path, _args: &[String]) -> Result<Option<String>> {
        bail!("generic shell cannot spawn terminal tabs")
    }

    fn split_pane(
        &self,
        _target_pane: Option<&str>,
        _dir: SplitDirection,
        _percent: u8,
        _cwd: &Path,
        _args: &[String],
    ) -> Result<Option<String>> {
        bail!("generic shell cannot split terminal panes")
    }

    fn focus_pane(&self, _pane_id: &str) -> Result<()> {
        bail!("generic shell cannot focus terminal panes")
    }

    fn kill_pane(&self, _pane_id: &str) -> Result<()> {
        bail!("generic shell cannot kill terminal panes")
    }
}
