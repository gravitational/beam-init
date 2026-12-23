use std::collections::BTreeMap;
use std::process;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};

use beam_init::system::getrandom;
use beam_init::{BOOTSTRAP_NAME, sanitize};
use beam_init_api::ServiceStatusKind;
use beam_init_client::blocking::Client;

const VERSION: &str = match option_env!("BEAM_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
const GIT_SHA: &str = match option_env!("GIT_SHA") {
    Some(sha) => sha,
    None => "unknown",
};

mod terminal;

fn show_error_and_exit<T>(err: beam_init_client::Error) -> T {
    match err {
        beam_init_client::Error::Response { status, body } if status.is_client_error() => {
            eprintln!("{body}")
        }
        beam_init_client::Error::SocketNotFound => eprintln!(
            "{err}\nhint: beamctl only works inside containers that use beam-init as init process"
        ),
        _ => eprintln!("{err}"),
    }

    process::exit(1);
}

#[derive(Debug, clap::Parser)]
struct Cli {
    /// Format output as json, if available
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

/// Service manager client for beams
#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Create and start a service
    Start {
        /// Name of the service to create
        #[arg(long)]
        name: Option<String>,
        /// Tag to associate this service with
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        labels: Vec<Label>,

        /// Start the service with a dedicated pseudoterminal and automatically attach to it
        #[arg(long)]
        pty: bool,

        /// The command followed by its arguments to be started by beam-init
        #[arg(trailing_var_arg = true, index = 1, required = true, num_args = 1.., value_hint = clap::ValueHint::CommandWithArguments)]
        command: Vec<String>,

        #[arg(long)]
        restart_policy: Option<RestartPolicy>,

        #[command(flatten)]
        liveness: Option<LivenessProbe>,

        /// Set environment variables for the service
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_key_value)]
        env: Vec<(String, String)>,

        // The amount of time, measured in seconds, a service has to shutdown after a SIGTERM before
        // it will be sent a SIGKILL. If unset, a SIGKILL is sent.
        #[arg(long, default_value_t = 0)]
        graceful_termination_period: u32,
    },
    /// Stop a service
    Stop {
        /// Name of the service to stop
        #[arg(
            index = 1,
            required_unless_present("selector"),
            conflicts_with("selector")
        )]
        name: Option<String>,
        /// Lookup service matching all comma-separated KEY=VALUE labels
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        selector: Vec<Label>,
        /// Remove this service from the list of services.
        #[arg(long)]
        prune: bool,
    },
    /// Stop a service if currently running and start it again.
    Restart {
        /// Name of the service to restart
        #[arg(
            index = 1,
            required_unless_present("selector"),
            conflicts_with("selector")
        )]
        name: Option<String>,
        /// Lookup service matching all comma-separated KEY=VALUE labels
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        selector: Vec<Label>,
    },
    /// Freeze all processes of a service
    Freeze {
        /// Name of the service to freeze
        #[arg(
            index = 1,
            required_unless_present("selector"),
            conflicts_with("selector")
        )]
        name: Option<String>,
        /// Lookup service matching all comma-separated KEY=VALUE labels
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        selector: Vec<Label>,
    },
    /// Resume all processes of a service
    Thaw {
        /// Name of the service to thaw
        #[arg(
            index = 1,
            required_unless_present("selector"),
            conflicts_with("selector")
        )]
        name: Option<String>,
        /// Lookup service matching all comma-separated KEY=VALUE labels
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        selector: Vec<Label>,
    },
    /// Show information about a service
    Show {
        /// Name of the service to show
        #[arg(index = 1)]
        name: String,
    },
    /// List all services
    List {
        /// Lookup service matching all comma-separated KEY=VALUE labels
        #[arg(long, value_delimiter=',', value_parser = parse_label)]
        selector: Vec<Label>,
    },
    /// Show logs of a service
    Logs {
        /// Name of the service to fetch logs from
        #[arg(index = 1)]
        name: String,
        /// Follow logs as they are produced. If not enabled a snapshot of the logs will be shown.
        #[arg(long)]
        follow: bool,
    },
    /// Attach to the PTY of a running service
    Attach {
        /// Name of the service to attach to
        #[arg(index = 1)]
        name: String,
    },
    /// Generate command-line completions for the given shell.
    Completions {
        /// Shell to generate completions for.
        shell: Shell,
    },
    /// Show the version of beamctl and beam-init
    Version,
    /// Wait for a service state
    Wait {
        /// The name of the service
        #[arg(index = 1)]
        name: String,

        /// The service state to wait for.
        #[arg(long)]
        state: ServiceStatusKind,

        /// Length of time in seconds to wait for.
        #[arg(long, value_parser = parse_duration_seconds)]
        timeout: Option<Duration>,
    },
    #[cfg(testing)]
    TestingGetPtyFromStore {
        #[arg(index = 1)]
        name: String,
    },
}

/// A key-value pair.
type Label = (String, String);

/// The restart policy for a service
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum RestartPolicy {
    /// Service restarts any time it exits
    Always,
    /// Service restarts only on non-zero exit codes
    OnError,
    /// Service never restarts
    Never,
}

// Defaults are from https://github.com/kubernetes/kubernetes/blob/master/pkg/apis/core/v1/defaults.go.
//
// The fields are optional, and only when the port is specified are the other fields accepted.
#[derive(Debug, Clone, clap::Args)]
struct LivenessProbe {
    /// Port the liveness probe connects to.
    #[arg(long = "liveness-port", required = false)]
    port: u16,

    /// HTTP request path for the liveness probe
    #[arg(long = "liveness-path", default_value = "/livez", requires = "port")]
    path: String,

    /// Maximum retries after consecutive failed probes before probing stops
    #[arg(
        long = "liveness-max-retries",
        default_value = "1024",
        requires = "port"
    )]
    max_retries: usize,

    /// Delay before the first probe, in seconds
    #[arg(long = "liveness-initial-delay-seconds", value_parser = parse_duration_seconds, default_value = "0", requires = "port")]
    initial_delay: Duration,

    /// Request timeout and delay between probe attempts, in seconds
    #[arg(long = "liveness-period-seconds", value_parser = parse_duration_seconds, default_value = "10", requires = "port")]
    period: Duration,

    /// Consecutive probe failures required to restart the service
    #[arg(
        long = "liveness-failure-threshold",
        default_value_t = 3,
        requires = "port"
    )]
    failure_threshold: usize,
}

impl From<RestartPolicy> for beam_init_api::RestartPolicy {
    fn from(value: RestartPolicy) -> Self {
        match value {
            RestartPolicy::Always => Self::Always,
            RestartPolicy::OnError => Self::OnError,
            RestartPolicy::Never => Self::Never,
        }
    }
}

impl From<LivenessProbe> for beam_init_api::Probe {
    fn from(value: LivenessProbe) -> Self {
        let LivenessProbe {
            port,
            path,
            max_retries,
            initial_delay,
            period,
            failure_threshold,
        } = value;

        Self {
            port,
            path,
            max_retries,
            initial_delay,
            period,
            failure_threshold,
        }
    }
}

fn parse_duration_seconds(s: &str) -> Result<Duration, std::num::ParseIntError> {
    Ok(Duration::from_secs(s.parse()?))
}

#[derive(Debug)]
enum ParseLabelError {
    InvalidKeyValue(String),
    NotKeyValue,
}

impl std::fmt::Display for ParseLabelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotKeyValue => write!(f, "not a key-value pair")?,
            Self::InvalidKeyValue(value) => write!(f, "'{value}' is not a valid key-value pair")?,
        }
        Ok(())
    }
}

impl std::error::Error for ParseLabelError {}

fn parse_label(label: &str) -> Result<(String, String), ParseLabelError> {
    if label.chars().any(|ch| ch.is_control()) {
        return Err(ParseLabelError::InvalidKeyValue(label.to_owned()));
    }

    let Some((key, value)) = label.split_once('=') else {
        return Err(ParseLabelError::NotKeyValue);
    };

    if value.find('=').is_some() {
        return Err(ParseLabelError::InvalidKeyValue(label.to_owned()));
    }

    Ok((key.to_owned(), value.to_owned()))
}

fn main() {
    let args = Cli::parse();

    let client = Client::new().unwrap_or_else(show_error_and_exit);

    match args.command {
        Command::Start {
            name,
            labels,
            command,
            restart_policy,
            liveness,
            pty,
            env,
            graceful_termination_period,
        } => {
            let name = name.unwrap_or_else(gen_name);
            let labels = BTreeMap::from_iter(labels);
            let env = env.into_iter().collect();
            let _resp = client
                .create_service(
                    &name,
                    beam_init_api::CreateService {
                        cmd: command[0].clone(),
                        args: command[1..].to_owned(),
                        env,
                        restart_policy: restart_policy.map(Into::into).unwrap_or_default(),
                        liveness: liveness.map(Into::into),
                        pty,
                        labels,
                        graceful_termination_period,
                    },
                )
                .unwrap_or_else(show_error_and_exit);
            eprintln!("Started service {name}");

            if pty {
                attach(client, name);
            }
        }
        Command::Stop {
            name,
            selector,
            prune,
        } => {
            for name in service_match(&client, name, selector) {
                client
                    .stop_service(&name, prune)
                    .unwrap_or_else(show_error_and_exit)
            }
        }
        Command::Restart { name, selector } => {
            for name in service_match(&client, name, selector) {
                client
                    .restart_service(&name)
                    .unwrap_or_else(show_error_and_exit);
            }
        }
        Command::Freeze { name, selector } => {
            for name in service_match(&client, name, selector) {
                client
                    .freeze_service(&name)
                    .unwrap_or_else(show_error_and_exit);
            }
        }
        Command::Thaw { name, selector } => {
            for name in service_match(&client, name, selector) {
                client
                    .thaw_service(&name)
                    .unwrap_or_else(show_error_and_exit);
            }
        }
        Command::Logs { name, follow } => {
            let name = prefix_match(&client, name);
            if follow {
                let mut resp = client
                    .follow_logs(&name)
                    .unwrap_or_else(show_error_and_exit);
                std::io::copy(&mut resp, &mut std::io::stdout()).unwrap();
            } else {
                let logs = client.logs(&name).unwrap_or_else(show_error_and_exit);
                print!("{logs}");
            }
        }
        Command::Show { name } => {
            let name = prefix_match(&client, name);
            let service = client
                .show_service(&name)
                .unwrap_or_else(show_error_and_exit);

            if args.json {
                serde_json::to_writer_pretty(std::io::stdout(), &service).unwrap();
                println!();
            } else {
                // Handle formatting if there are no arguments.
                let labels = if service.labels.is_empty() {
                    format_args!("")
                } else {
                    format_args!(" [{}]", display_labels(service.labels))
                };

                let name = sanitize(name);
                let commandline = std::iter::once(service.cmd)
                    .chain(service.args)
                    .map(sanitize)
                    .collect::<Vec<_>>()
                    .join(" ");

                println!("{name}{labels} ({}): {commandline}", service.status);
            }
        }
        Command::List { selector } => {
            let mut services = client.list_services().unwrap_or_else(show_error_and_exit);

            if !selector.is_empty() {
                let selector = BTreeMap::from_iter(selector);

                services.retain(|service_name, _| {
                    let labels = client
                        .show_service(service_name)
                        .unwrap_or_else(show_error_and_exit)
                        .labels;

                    keys_match(&selector, &labels)
                })
            }

            if args.json {
                serde_json::to_writer_pretty(std::io::stdout(), &services).unwrap();
                println!();
            } else {
                for (name, status) in services {
                    let name = sanitize(name);
                    println!("{name} ({status})");
                }
            }
        }
        Command::Attach { name } => {
            let name = prefix_match(&client, name);
            attach(client, name);
        }
        Command::Completions { shell } => {
            let mut command = Cli::command();
            generate(shell, &mut command, "beamctl", &mut std::io::stdout());
        }
        Command::Version => {
            println!("beamctl: Version: {} - SHA: {}", VERSION, GIT_SHA);
            let resp = client.version().unwrap_or_else(show_error_and_exit);
            println!("beam-init: Version: {} - SHA: {}", resp.version, resp.sha);
        }
        Command::Wait {
            name,
            state,
            timeout,
        } => {
            let name = prefix_match(&client, name);
            let status = client
                .wait_service_state(&name, state, timeout)
                .unwrap_or_else(show_error_and_exit);

            if args.json {
                serde_json::to_writer_pretty(std::io::stdout(), &status).unwrap();
                println!();
            } else {
                println!("{name} ({status})");
            }
        }
        #[cfg(testing)]
        Command::TestingGetPtyFromStore { name } => {
            if get_pty_from_store(&name).is_none() {
                eprintln!("pty not found in store");
                process::exit(1);
            }
        }
    }
}

/// Attach to the given service
fn attach(client: Client, name: String) {
    let Some(pty) = get_pty_from_store(&name) else {
        let service = client
            .show_service(&name)
            .unwrap_or_else(show_error_and_exit);
        match service.status {
            beam_init_api::ServiceStatus::Running { pty: None, .. }
            | beam_init_api::ServiceStatus::Frozen { pty: None, .. } => {
                println!("service {name} does not have a pty attached");
                return;
            }
            _ => {
                println!("could not attach to {name} ({})", service.status);
                return;
            }
        }
    };

    // we must get rid of the client before entering the terminal, because
    // it interferes with signal handling
    drop(client);

    if let Err(err) = terminal::manage(&name, pty) {
        println!("pty error for service {name} ({})", err);
        process::exit(1);
    } else {
        // Retrieve the new status, which could have changed.
        let client = Client::new().unwrap_or_else(show_error_and_exit);
        let service = client
            .show_service(&name)
            .unwrap_or_else(show_error_and_exit);

        println!("detached from {name} ({})", service.status);
        if matches!(service.status, beam_init_api::ServiceStatus::Running { .. }) {
            println!("to reattach use `beamctl attach {name}`");
        }
    }
}

/// Retrieve a file descriptor over the dedicated socket
fn get_pty_from_store(name: &str) -> Option<std::os::fd::OwnedFd> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use beam_init::system::unix_socket::socket_recv_fd;

    let mut socket = UnixStream::connect(beam_init_api::PTY_SOCKET_PATH).unwrap();
    socket.write_all(&[name.len().try_into().unwrap()]).unwrap();
    socket.write_all(name.as_bytes()).unwrap();
    let (_len, fd) = socket_recv_fd(&socket, &mut [0]).unwrap();
    fd
}

/// Checks whether all the values indexed by selector have the indicated values
fn keys_match(selector: &BTreeMap<String, String>, labels: &BTreeMap<String, String>) -> bool {
    selector
        .keys()
        .filter_map(|k| labels.get(k))
        .eq(selector.values())
}

/// Match services based on a prefix of the name or based on a tag selection
fn service_match(
    client: &Client,
    name: Option<String>,
    selector: Vec<Label>,
) -> Box<dyn Iterator<Item = String> + '_> {
    if selector.is_empty() {
        let name = prefix_match(client, name.expect("name to be present"));
        Box::new(std::iter::once(name))
    } else {
        debug_assert!(name.is_none());
        let selector = BTreeMap::from_iter(selector);

        let services = client.list_services().unwrap_or_else(show_error_and_exit);

        let results = services.into_keys().filter(move |service_name| {
            let labels = client
                .show_service(service_name)
                .unwrap_or_else(show_error_and_exit)
                .labels;

            keys_match(&selector, &labels)
        });

        Box::new(results)
    }
}

/// As a userfriendliness feature, allow the user to match a service by only
/// matching a prefix instead of the full service name.
fn prefix_match(client: &Client, name: String) -> String {
    let mut services = client.list_services().unwrap_or_else(show_error_and_exit);

    let mut service_names = services
        .split_off(&name)
        .into_keys()
        .take_while(|key| key.starts_with(&name));

    if let Some(found_name) = service_names.next()
        && let None = service_names.next()
        && found_name != BOOTSTRAP_NAME
    {
        // the prefix uniquely defines exactly one service
        found_name
    } else {
        name
    }
}

fn gen_name() -> String {
    let mut buf = [0u8; 8];
    getrandom(&mut buf);
    format!("{:016x}", u64::from_ne_bytes(buf))
}

fn parse_key_value(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once("=")
        .ok_or_else(|| format!("invalid KEY=VALUE: `=` not found in {s}"))?;
    if k.is_empty() {
        return Err("environment variable key cannot be empty".to_owned());
    }
    Ok((k.to_owned(), v.to_owned()))
}

// https://doc.rust-lang.org/std/iter/struct.Intersperse.html is not stable yet, but we can lego it
fn intersperse<Sep, T, Iter>(sep: Sep, iter: Iter) -> impl Iterator<Item = T>
where
    Iter: Iterator<Item = T> + ExactSizeIterator,
    Sep: Copy,
    T: From<Sep>,
{
    let len = iter.len();
    let alternated = iter.flat_map(move |item| [item, sep.into()]);
    alternated.take(if len == 0 { 0 } else { 2 * len - 1 })
}

fn display_labels(labels: BTreeMap<String, String>) -> String {
    if labels.is_empty() {
        return String::new();
    }

    intersperse(
        ",",
        labels.into_iter().map(|(key, value)| {
            let key = sanitize(key);
            let value = sanitize(value);
            format!("{key}={value}")
        }),
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clap_config_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    mod liveness {
        use super::*;

        fn parse(args: &[&str]) -> Option<LivenessProbe> {
            let argv = [&["beamctl", "start"], args, &["--", "sleep", "10"]].concat();
            match Cli::try_parse_from(argv).expect("should parse").command {
                Command::Start { liveness, .. } => liveness,
                other => panic!("expected a Start command, got {other:?}"),
            }
        }

        #[test]
        fn no_flags() {
            assert!(parse(&[]).is_none());
        }

        #[test]
        fn port_enables_probe_with_defaults() {
            let probe = parse(&["--liveness-port", "8080"]).unwrap();
            assert_eq!(probe.port, 8080);

            // The defaults.
            assert_eq!(probe.path, "/livez");
            assert_eq!(probe.initial_delay, Duration::from_secs(0));
            assert_eq!(probe.period, Duration::from_secs(10));
            assert_eq!(probe.failure_threshold, 3);
            assert_eq!(probe.max_retries, 1024);
        }

        #[test]
        fn flags_without_port_are_rejected() {
            // The other liveness flags should only parse when a port has been specified.
            let flags = [
                vec!["--liveness-path", "/x"],
                vec!["--liveness-initial-delay-seconds", "5"],
                vec!["--liveness-period-seconds", "2"],
                vec!["--liveness-failure-threshold", "1"],
                vec!["--liveness-max-retries", "32"],
            ];

            for flag in flags {
                let argv = [
                    &["beamctl", "start"],
                    flag.as_slice(),
                    &["--", "sleep", "10"],
                ]
                .concat();
                assert!(
                    Cli::try_parse_from(argv).is_err(),
                    "{flag:?} without `--liveness-port` should be rejected",
                );
            }
        }
    }

    #[test]
    fn test_intersperse() {
        assert_eq!(
            intersperse(0, None.into_iter()).collect::<Vec<u8>>(),
            Vec::<u8>::new(),
        );
        assert_eq!(
            intersperse(0, [1].into_iter()).collect::<Vec<u8>>(),
            vec![1]
        );
        assert_eq!(
            intersperse(0, [1, 2].into_iter()).collect::<Vec<u8>>(),
            vec![1, 0, 2]
        );
        assert_eq!(
            intersperse(0, [1, 2, 3].into_iter()).collect::<Vec<u8>>(),
            vec![1, 0, 2, 0, 3]
        );
    }
}
