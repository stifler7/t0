pub mod config;
pub mod detect;

pub use config::{
    GeneralConfig, HooksConfig, LaunchMode, ProfileConfig, ServerConfig, ShellConfig, T0Config,
};
pub use detect::{expand_tilde, git_branch, tailscale_ip};
