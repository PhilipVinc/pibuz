use clap::{FromArgMatches, Parser, Subcommand};

mod adapter;
mod api;
mod cli;
mod config;
mod daemon;
mod daemon_nudge;
mod events_bridge;
mod hooks;
mod lock;
mod mute;
mod paths;
mod qconnect;
mod state;
mod stream_reports;

pub(crate) const API_VERSION: u32 = 1;

/// The version this build reports everywhere (`pibuz version`, `--version`,
/// `/api/status`, the Connect device's softwareVersion). Normally the Cargo
/// version — releases are tagged to match it and CI checks that, so a release
/// build needs no override.
///
/// `PIBUZ_BUILD_ID` exists for the case Cargo.toml cannot express: a binary
/// built straight from a working tree and installed on a Pi, which
/// `scripts/pibuz-to-pi.sh` stamps `2.4.0.local-<sha>-dirty` so it can be
/// identified later. Compile-time (`option_env!`), never read at runtime.
pub(crate) const VERSION: &str = match option_env!("PIBUZ_BUILD_ID") {
    Some(id) => id,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(name = "pibuz", version = VERSION, arg_required_else_help = true,
          about = "Pibuz — headless Qobuz Connect daemon")]
struct Cli {
    /// Target daemon (default 127.0.0.1:8182; env QBZD_HOST)
    #[arg(long, global = true)]
    host: Option<String>,
    // Parsed and never read. Hidden rather than removed, so a script that
    // passes `-q` keeps working.
    #[arg(short, long, global = true, hide = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground (systemd ExecStart)
    Run,
    /// What the daemon is doing: connection, playback, audio device
    Status {
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Also show the memory, cache and buffer sections
        #[arg(short, long)]
        verbose: bool,
    },
    /// Check that the daemon is answering
    Ping {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// One-line now-playing
    Now {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Stream live daemon events (SSE); default = newline-delimited JSON
    Watch {
        /// Print the raw event stream as the daemon sends it
        #[arg(long)]
        raw: bool,
    },
    /// Shuffle: on | off | toggle (bare = toggle)
    Shuffle { mode: Option<String> },
    /// Repeat: off | all | one
    Repeat { mode: String },
    /// Resume (bare) or play content: album:ID | track:ID | artist:ID | playlist:ID | URL
    Play { content: Option<String> },
    /// Pause
    Pause,
    /// Play if paused, pause if playing
    Toggle,
    /// Stop
    Stop,
    /// Next track
    Next,
    /// Previous track
    Prev,
    /// Absolute secs, +N/-N, or mm:ss
    Seek { position: String },
    /// Bare = read; 0-100, +N, -N
    Volume {
        value: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Mute: on | off (bare = toggle)
    Mute { state: Option<String> },
    /// Same as `mute off`
    Unmute,
    /// Show and edit the play queue
    Queue {
        #[command(subcommand)]
        cmd: QueueCmd,
    },
    /// Show and change the settings: audio output, playback, Qobuz Connect, hooks
    Settings {
        #[command(subcommand)]
        cmd: SettingsCmd,
    },
    // Deprecated, and hidden from `--help`: each verb is one `settings set
    // qconnect.*` key. Kept working because moOde 10.3.7's renderer.php runs
    // `pibuz qconnect enable` on every start; remove once a moOde release no
    // longer does.
    #[command(hide = true)]
    Qconnect {
        #[command(subcommand)]
        cmd: QconnectCmd,
    },
    /// Where pibuz keeps its files, and pibuz.toml (control port, token, log level)
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Print the version
    Version {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Generate an init service file (systemd/openrc/runit); prints to stdout
    Service {
        /// systemd | openrc | runit (auto-detected from the running init if omitted)
        init: Option<String>,
        /// User the service runs as (default: current user)
        #[arg(long)]
        user: Option<String>,
        /// Path to the pibuz binary (default: this executable, else /usr/bin/pibuz)
        #[arg(long)]
        bin: Option<String>,
        /// systemd: emit a SYSTEM unit (runs as --user) instead of a user unit
        #[arg(long)]
        system: bool,
    },
    /// Shell completions (hidden; for packagers)
    #[command(hide = true)]
    Completions { shell: clap_complete::Shell },
}

/// The top-level help lists the commands in these sections, in this order,
/// instead of clap's single "Commands:" list (clap 4 allows one subcommand
/// heading per command). Every visible subcommand must appear exactly once;
/// a test holds that.
const HELP_SECTIONS: &[(&str, &[&str])] = &[
    (
        "Pibuz",
        &[
            "run", "status", "ping", "watch", "settings", "config", "service", "version", "help",
        ],
    ),
    ("Queue", &["queue", "shuffle", "repeat"]),
    (
        "Music control",
        &[
            "now", "play", "pause", "toggle", "stop", "next", "prev", "seek", "volume", "mute",
            "unmute",
        ],
    ),
];

/// `Cli::command()` with the top-level help grouped by `HELP_SECTIONS`.
fn command_with_sections() -> clap::Command {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    cmd.build(); // materialises the auto-generated `help` subcommand
    let styles = cmd.get_styles();
    let (header, literal) = (*styles.get_header(), *styles.get_literal());
    let width = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .map(|s| s.get_name().len())
        .max()
        .unwrap_or(0);
    let mut sections = String::new();
    for (title, names) in HELP_SECTIONS {
        sections += &format!("{header}{title} commands:{header:#}\n");
        for name in *names {
            let about = cmd
                .find_subcommand(name)
                .and_then(|s| s.get_about())
                .map(|a| a.to_string())
                .unwrap_or_default();
            sections += &format!("  {literal}{name}{literal:#}");
            if !about.is_empty() {
                let pad = width - name.len() + 2;
                sections += &format!("{:pad$}{about}", "");
            }
            sections.push('\n');
        }
        sections.push('\n');
    }
    // What every key accepts, where someone about to set one will look. Built
    // at run time because one list comes from the protocol.
    let cmd = cmd.mut_subcommand("settings", |settings| {
        settings.mut_subcommand("set", |set| set.after_help(cli::settings::key_reference()))
    });
    cmd.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{sections}\
         {header}Options:{header:#}\n{{options}}"
    ))
}

#[derive(Subcommand)]
enum QueueCmd {
    /// List the queue, numbered from 1
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a track (its Qobuz id) at the end of the queue
    Add {
        track_id: u64,
        /// Add it right after the current track instead
        #[arg(long)]
        next: bool,
    },
    /// Remove the track at a 1-based position
    Remove { index: usize },
    /// Empty the queue
    Clear {
        /// Keep the track that is playing
        #[arg(long)]
        keep_current: bool,
    },
    /// Reorder a 1-based position to another
    Move { from: usize, to: usize },
    /// Jump to (play) a 1-based position
    Jump { position: usize },
    /// Stop after the current track (or `off` to clear)
    StopAfter { arg: Option<String> },
}

#[derive(Subcommand)]
enum RecoCmd {
    Playlist {
        id: u64,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        ids: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum FavCmd {
    List {
        #[arg(long = "type")]
        kind: Option<String>,
        #[arg(long)]
        ids: bool,
        #[arg(long)]
        json: bool,
    },
    Add {
        fav_type: String,
        id: Option<String>,
        #[arg(long)]
        current: bool,
    },
    Remove {
        fav_type: String,
        id: String,
    },
}

#[derive(Subcommand)]
enum PlaylistCmd {
    List {
        #[arg(long)]
        json: bool,
    },
    Show {
        id: u64,
        #[arg(long)]
        ids: bool,
        #[arg(long)]
        json: bool,
    },
    /// Create a playlist
    Create {
        name: String,
        #[arg(long)]
        desc: Option<String>,
        #[arg(long)]
        public: bool,
    },
    /// Rename / re-describe / change visibility
    Edit {
        id: u64,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        desc: Option<String>,
        #[arg(long)]
        public: bool,
        #[arg(long)]
        private: bool,
    },
    /// Delete an owned playlist (requires --yes)
    Rm {
        id: u64,
        #[arg(long)]
        yes: bool,
    },
    /// Add tracks (ids, or - to read from stdin)
    Add { id: u64, track_ids: Vec<String> },
    /// Remove tracks (plain track ids)
    Remove { id: u64, track_ids: Vec<String> },
}

#[derive(Subcommand)]
enum SettingsCmd {
    /// Save every setting to a JSON file, to copy to another box
    Export {
        /// Where to write it (default: a dated file in the current folder)
        file: Option<String>,
        /// Also export stored credentials, if there are any
        #[arg(long)]
        include_auth: bool,
    },
    /// Apply settings from a file written by `settings export`
    Import {
        file: String,
        /// Also import the credentials in it, if there are any
        #[arg(long)]
        include_auth: bool,
        // OLD=NEW, repeatable. Validated and then unused: it remapped library
        // folders, which pibuz does not have. Hidden, kept for scripts.
        #[arg(long, hide = true)]
        remap: Vec<String>,
        /// Show what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Every setting and its current value
    Show {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Change one setting; `pibuz settings set --help` lists every key
    Set {
        /// The setting, such as audio.device (all of them are listed below)
        key: String,
        /// Its new value
        // `allow_hyphen_values` because a setting's value may legitimately
        // start with `-`: `audio.normalization_target_lufs` is NEGATIVE at
        // every usable setting, its own default included. Without this, clap
        // reads `-14` as an unknown short flag and
        // `settings set audio.normalization_target_lufs -14` fails with
        // "unexpected argument '-1' found" — the one key the CLI could not
        // write at all, and the failure looked like a typo rather than a bug.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
}

#[derive(Subcommand)]
enum QconnectCmd {
    Enable,
    Disable,
    Name { name: String },
}

// The tokenless default has no rotation verb: `config` is just path|show.
// Rotating the opt-in [server] token = edit pibuz.toml + restart.
#[derive(Subcommand)]
enum ConfigCmd {
    /// Every folder and file pibuz reads or writes
    Path,
    /// The pibuz.toml settings: control API address, token, log level
    Show {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() {
    // Install the rustls process-level `CryptoProvider`
    qbz_app::ensure_crypto_provider();

    let cli =
        Cli::from_arg_matches(&command_with_sections().get_matches()).unwrap_or_else(|e| e.exit());
    let code = match cli.cmd {
        Cmd::Version { json } => {
            if json {
                println!(
                    "{{\"version\":\"{}\",\"api_version\":{}}}",
                    VERSION, API_VERSION
                );
            } else {
                println!("Pibuz {} (api v{})", VERSION, API_VERSION);
            }
            0
        }
        Cmd::Service {
            init,
            user,
            bin,
            system,
        } => cli::service::service(init, user, bin, system),
        Cmd::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(shell, &mut Cli::command(), "pibuz", &mut std::io::stdout());
            0
        }
        Cmd::Run => {
            // Phase 1: resolve the config root and load pibuz.toml. The config's
            // `data_root` (a container override) can redirect the data/cache
            // roots, so resolve those in phase 2 once it is known.
            let bootstrap = paths::ProfileRoots::resolve(None, None);
            let cfg_path = bootstrap.config_file();
            let (cfg, warns) = match config::PibuzConfig::load(&cfg_path) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    eprintln!("  → fix or remove the config:  {}", cfg_path.display());
                    std::process::exit(1);
                }
            };
            // Phase 2: honor an explicit `data_root` container override.
            let data_root = cfg.data_root.clone();
            let roots =
                paths::ProfileRoots::resolve(None, data_root.as_deref().map(std::path::Path::new));
            match daemon::run(roots, cfg, warns).await {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Cmd::Status { json, verbose } => {
            // The CLI reads only local pibuz.toml (for the opt-in token); the
            // config root is always at its XDG default.
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::status::status(cli.host, json, verbose, &roots).await
        }
        Cmd::Ping { json } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::status::ping(cli.host, json, &roots).await
        }
        Cmd::Now { json } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::now(cli.host, json, &roots).await
        }
        Cmd::Watch { raw } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::watch::watch(cli.host, raw, &roots).await
        }
        Cmd::Shuffle { mode } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::mode::shuffle(cli.host, mode, &roots).await
        }
        Cmd::Repeat { mode } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::mode::repeat(cli.host, mode, &roots).await
        }
        Cmd::Play { content } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::play::play(cli.host, content, &roots).await
        }
        Cmd::Pause => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::pause(cli.host, &roots).await
        }
        Cmd::Toggle => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::toggle(cli.host, &roots).await
        }
        Cmd::Stop => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::stop(cli.host, &roots).await
        }
        Cmd::Next => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::next(cli.host, &roots).await
        }
        Cmd::Prev => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::prev(cli.host, &roots).await
        }
        Cmd::Seek { position } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::seek(cli.host, &roots, position).await
        }
        Cmd::Volume { value, json } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::volume(cli.host, &roots, value, json).await
        }
        Cmd::Mute { state } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::mute(cli.host, &roots, state).await
        }
        Cmd::Unmute => {
            let roots = paths::ProfileRoots::resolve(None, None);
            cli::transport::mute(cli.host, &roots, Some("off".to_string())).await
        }
        Cmd::Queue { cmd } => {
            let roots = paths::ProfileRoots::resolve(None, None);
            match cmd {
                QueueCmd::List { json } => cli::queue::list(cli.host, json, &roots).await,
                QueueCmd::Add { track_id, next } => {
                    cli::queue::add(cli.host, &roots, track_id, next).await
                }
                QueueCmd::Remove { index } => cli::queue::remove(cli.host, &roots, index).await,
                QueueCmd::Clear { keep_current } => {
                    cli::queue::clear(cli.host, &roots, keep_current).await
                }
                QueueCmd::Move { from, to } => cli::queue::move_(cli.host, &roots, from, to).await,
                QueueCmd::Jump { position } => cli::queue::jump(cli.host, &roots, position).await,
                QueueCmd::StopAfter { arg } => cli::queue::stop_after(cli.host, &roots, arg).await,
            }
        }

        Cmd::Settings { cmd } => {
            let roots = login_roots();
            match cmd {
                SettingsCmd::Show { json } => cli::settings::show(json, &roots),
                SettingsCmd::Set { key, value } => cli::settings::set(&roots, &key, &value),
                SettingsCmd::Export { file, include_auth } => {
                    cli::settings::export(&roots, file, include_auth)
                }
                SettingsCmd::Import {
                    file,
                    include_auth,
                    remap,
                    dry_run,
                } => cli::settings::import(&roots, &file, include_auth, &remap, dry_run).await,
            }
        }
        Cmd::Qconnect { cmd } => {
            let roots = login_roots();
            // stderr, so a script reading stdout sees exactly what it did.
            let instead = match &cmd {
                QconnectCmd::Enable => "pibuz settings set qconnect.startup_mode on",
                QconnectCmd::Disable => "pibuz settings set qconnect.startup_mode off",
                QconnectCmd::Name { .. } => "pibuz settings set qconnect.device_name \"<name>\"",
            };
            eprintln!("note: `pibuz qconnect` is deprecated and will be removed; use `{instead}`");
            match cmd {
                QconnectCmd::Enable => cli::settings::qconnect_enable(&roots),
                QconnectCmd::Disable => cli::settings::qconnect_disable(&roots),
                QconnectCmd::Name { name } => cli::settings::qconnect_name(&roots, &name),
            }
        }
        Cmd::Config { cmd } => {
            let roots = login_roots();
            match cmd {
                ConfigCmd::Path => cli::settings::config_path(&roots),
                ConfigCmd::Show { json } => cli::settings::config_show(json, &roots),
            }
        }
    };
    std::process::exit(code);
}

/// Resolve the daemon profile roots for a local CLI settings operation.
/// `settings` and `qconnect` write into the data root and nudge the LOCAL
/// daemon, so — like `run` — they (and `config`) honor a `pibuz.toml`
/// `data_root` override while keeping the config root at its XDG default.
fn login_roots() -> paths::ProfileRoots {
    let bootstrap = paths::ProfileRoots::resolve(None, None);
    let cfg_path = bootstrap.config_file();
    let data_root = config::PibuzConfig::load(&cfg_path)
        .ok()
        .and_then(|(c, _)| c.data_root);
    paths::ProfileRoots::resolve(None, data_root.as_deref().map(std::path::Path::new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_sections_list_every_visible_command_once() {
        let cmd = command_with_sections();
        let mut listed: Vec<&str> = HELP_SECTIONS
            .iter()
            .flat_map(|(_, n)| n.iter().copied())
            .collect();
        let mut visible: Vec<&str> = cmd
            .get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(|s| s.get_name())
            .collect();
        listed.sort_unstable();
        visible.sort_unstable();
        assert_eq!(listed, visible);
    }
}
