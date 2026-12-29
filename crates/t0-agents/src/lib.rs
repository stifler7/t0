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
    GuardrailDecision, GuardrailLevel, ProfileAnalytics, ProfileUsageTotals, QuotaStatus,
    UsageAnalytics, UsageSummary, compute_usage_analytics, evaluate_profile_guardrail,
    evaluate_profile_guardrail_for_config, evaluate_quota_guardrail, fetch_live_quotas,
    recommend_next_profile, recommend_next_profile_guarded, scan_all_profiles,
    shared_canonical_home_peers,
};
