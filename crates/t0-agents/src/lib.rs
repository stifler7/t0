pub mod hooks;
pub mod transcript;
pub mod usage;

pub use hooks::{
    AgentState, HookEnvelope, handle_hook_stdin, install_hooks, normalize_hook_event,
    uninstall_hooks,
};
pub use transcript::{
    TranscriptEntry, read_recent_transcript, read_transcript_file, read_transcript_file_confined,
};
pub use usage::{
    GuardrailLevel, ProfileUsageTotals, QuotaStatus, UsageSummary, evaluate_quota_guardrail,
    fetch_live_quotas, recommend_next_profile, scan_all_profiles,
};
