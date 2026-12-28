//! Running `corefarm-helper` and `corefarm-coordinator` as Windows services.
//!
//! ```text
//! corefarm-helper service install [--manual] [--account ACCOUNT] [-- HELPER OPTIONS]
//! corefarm-helper service uninstall | start | stop
//! corefarm-helper --service HELPER OPTIONS      (what the service manager runs)
//! ```
//!
//! The service manager starts the program with `--service`; it then reports
//! to the service manager, runs the normal main function in a thread and
//! exits when asked to stop. Under the service manager there is no console,
//! so stderr goes to `%ProgramData%\corefarm\log\<name>.log`.
//!
//! On other platforms these commands fail with a pointer to the systemd
//! units, but parsing is shared so it is tested everywhere.

use anyhow::{Result, bail};

/// The main function of a daemon, called with its command line arguments.
pub type RunFn = fn(Vec<String>) -> Result<()>;

/// How a program registers with the service manager.
#[derive(Debug, Clone, Copy)]
pub struct Service {
    /// Service name, also used for the log file.
    pub name: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
}

/// Built-in accounts a service can run as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Account {
    /// Few privileges, no network credentials: the default, as helpers run
    /// compilers on behalf of other machines.
    LocalService,
    NetworkService,
    LocalSystem,
}

impl Account {
    fn parse(s: &str) -> Result<Account> {
        Ok(match s {
            "local-service" => Account::LocalService,
            "network-service" => Account::NetworkService,
            "local-system" => Account::LocalSystem,
            _ => bail!("unknown account {s:?} (use local-service, network-service or local-system)"),
        })
    }

    /// The account name the service manager expects (`None`: LocalSystem).
    pub fn name(self) -> Option<&'static str> {
        match self {
            Account::LocalService => Some("NT AUTHORITY\\LocalService"),
            Account::NetworkService => Some("NT AUTHORITY\\NetworkService"),
            Account::LocalSystem => None,
        }
    }
}

/// A `service` subcommand.
#[derive(Debug, Clone, PartialEq)]
pub enum Manage {
    Install { auto_start: bool, account: Account, args: Vec<String> },
    Uninstall,
    Start,
    Stop,
}

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// Run normally, in the foreground.
    Run(Vec<String>),
    /// Run under the service manager (`--service`).
    Service(Vec<String>),
    Manage(Manage),
    Help,
}

const USAGE: &str = "\
usage: PROGRAM service install [--manual] [--account ACCOUNT] [-- OPTIONS]
       PROGRAM service uninstall | start | stop

Windows only; run from an elevated prompt.

  install     register PROGRAM as a service that starts with Windows, running
              `PROGRAM --service OPTIONS`. Put settings in a config file and pass
              `-- --config C:\\ProgramData\\corefarm\\config.toml`.
  --manual    don't start with Windows, only with `service start`
  --account   local-service (default), network-service or local-system
  uninstall   stop and remove the service
  start, stop start or stop the installed service";

pub fn parse(args: Vec<String>) -> Result<Mode> {
    if args.first().map(String::as_str) != Some("service") {
        if args.iter().any(|a| a == "--service") {
            return Ok(Mode::Service(args.into_iter().filter(|a| a != "--service").collect()));
        }
        return Ok(Mode::Run(args));
    }
    let mut it = args.into_iter().skip(1);
    let manage = match it.next().as_deref() {
        Some("install") => parse_install(it)?,
        Some("uninstall") => Manage::Uninstall,
        Some("start") => Manage::Start,
        Some("stop") => Manage::Stop,
        None | Some("-h" | "--help") => return Ok(Mode::Help),
        Some(other) => bail!("unknown service command {other:?}\n{USAGE}"),
    };
    Ok(Mode::Manage(manage))
}

fn parse_install(mut it: impl Iterator<Item = String>) -> Result<Manage> {
    let (mut auto_start, mut account) = (true, Account::LocalService);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--manual" => auto_start = false,
            "--account" => account = Account::parse(&it.next().unwrap_or_default())?,
            "--" => break,
            other => bail!("unknown option {other:?}; put the program's own options after `--`\n{USAGE}"),
        }
    }
    Ok(Manage::Install { auto_start, account, args: it.collect() })
}

/// Entry point for daemons: handles `service ...` and `--service`, and
/// otherwise calls `run`.
pub fn main(svc: &Service, args: Vec<String>, run: RunFn) -> Result<()> {
    match parse(args)? {
        Mode::Run(args) => run(args),
        Mode::Help => {
            println!("{}", USAGE.replace("PROGRAM", svc.name));
            Ok(())
        }
        Mode::Service(args) => imp::dispatch(svc, run, args),
        Mode::Manage(m) => imp::manage(svc, m),
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Manage, Result, RunFn, Service, bail};

    const NOT_WINDOWS: &str = "Windows services are only available on Windows; on Linux use the systemd units \
                               (https://thorsten-klein.github.io/corefarm/configuration/services.html)";

    pub fn dispatch(_: &Service, _: RunFn, _: Vec<String>) -> Result<()> {
        bail!("--service: {NOT_WINDOWS}")
    }

    pub fn manage(_: &Service, _: Manage) -> Result<()> {
        bail!("{NOT_WINDOWS}")
    }
}

#[cfg(windows)]
mod imp {
    use super::{Account, Manage, Result, RunFn, Service};
    use anyhow::Context;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
        ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
        ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    /// What `service_main` runs; the service manager's callback can't take
    /// arguments of ours.
    struct Job {
        name: &'static str,
        run: RunFn,
        args: Vec<String>,
    }

    static JOB: OnceLock<Job> = OnceLock::new();

    define_windows_service!(ffi_service_main, service_main);

    pub fn dispatch(svc: &Service, run: RunFn, args: Vec<String>) -> Result<()> {
        let _ = JOB.set(Job { name: svc.name, run, args });
        // Blocks until the service has stopped.
        service_dispatcher::start(svc.name, ffi_service_main)
            .context("--service only works when started by the service manager (`service start`)")
    }

    fn service_main(_: Vec<OsString>) {
        let Some(job) = JOB.get() else { return };
        redirect_stderr(job.name);
        if let Err(e) = run_service(job) {
            eprintln!("{}: {e:#}", job.name);
        }
    }

    enum Event {
        Stop,
        Exited(Result<()>),
    }

    fn status(state: ServiceState, exit_code: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(exit_code),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        }
    }

    fn run_service(job: &'static Job) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let stop = tx.clone();
        let handle = service_control_handler::register(job.name, move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop.send(Event::Stop);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        handle.set_service_status(status(ServiceState::Running, 0))?;
        let (run, args) = (job.run, job.args.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Event::Exited(run(args)));
        });
        // The daemons have no shutdown path of their own; returning from
        // here ends the process, which stops all their threads.
        let code = match rx.recv() {
            Ok(Event::Exited(Ok(()))) => 0,
            Ok(Event::Exited(Err(e))) => {
                eprintln!("{}: {e:#}", job.name);
                1
            }
            Ok(Event::Stop) | Err(_) => {
                eprintln!("[{}] stopping", job.name);
                0
            }
        };
        handle.set_service_status(status(ServiceState::Stopped, code))?;
        Ok(())
    }

    fn log_dir() -> PathBuf {
        let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| "C:\\ProgramData".into());
        base.join("corefarm").join("log")
    }

    /// Sends stderr to a log file. Rust looks up the standard handle on
    /// every write, so replacing it redirects `eprintln!`.
    fn redirect_stderr(name: &str) {
        use std::os::windows::io::IntoRawHandle;
        let dir = log_dir();
        let path = dir.join(format!("{name}.log"));
        // Keep at most one old log: services run for months.
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 10 << 20) {
            let _ = std::fs::rename(&path, dir.join(format!("{name}.log.old")));
        }
        let file = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&path));
        if let Ok(file) = file {
            // SAFETY: the handle stays open for the life of the process.
            unsafe {
                windows_sys::Win32::System::Console::SetStdHandle(
                    windows_sys::Win32::System::Console::STD_ERROR_HANDLE,
                    file.into_raw_handle() as _,
                );
            }
        }
    }

    pub fn manage(svc: &Service, m: Manage) -> Result<()> {
        match m {
            Manage::Install { auto_start, account, args } => install(svc, auto_start, account, args),
            Manage::Uninstall => uninstall(svc),
            Manage::Start => {
                open(svc, ServiceAccess::START)?.start::<&str>(&[])?;
                println!("started {}", svc.name);
                Ok(())
            }
            Manage::Stop => {
                open(svc, ServiceAccess::STOP)?.stop()?;
                println!("stopping {}", svc.name);
                Ok(())
            }
        }
    }

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
        ServiceManager::local_computer(None::<&str>, access)
            .context("cannot open the service manager (run from an elevated prompt)")
    }

    fn open(svc: &Service, access: ServiceAccess) -> Result<windows_service::service::Service> {
        manager(ServiceManagerAccess::CONNECT)?
            .open_service(svc.name, access)
            .with_context(|| format!("cannot open service {} (installed? elevated prompt?)", svc.name))
    }

    fn install(svc: &Service, auto_start: bool, account: Account, args: Vec<String>) -> Result<()> {
        let exe = std::env::current_exe().context("locate this program")?;
        let mut launch_arguments = vec![OsString::from("--service")];
        launch_arguments.extend(args.into_iter().map(OsString::from));
        let info = ServiceInfo {
            name: svc.name.into(),
            display_name: svc.display_name.into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: if auto_start { ServiceStartType::AutoStart } else { ServiceStartType::OnDemand },
            error_control: ServiceErrorControl::Normal,
            executable_path: exe.clone(),
            launch_arguments,
            dependencies: vec![],
            account_name: account.name().map(OsString::from),
            account_password: None,
        };
        let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
        // The restart action below also needs the right to start the service.
        let service = manager
            .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
            .with_context(|| format!("cannot create service {}", svc.name))?;
        service.set_description(svc.description)?;
        // Like `Restart=on-failure`: restart after 10 s, also when the
        // daemon exits with an error rather than crashing.
        service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(10),
            }]),
        })?;
        service.set_failure_actions_on_non_crash_failures(true)?;
        println!("installed {} ({}), logs in {}", svc.name, exe.display(), log_dir().display());
        println!("start it with: {} service start", svc.name);
        Ok(())
    }

    fn uninstall(svc: &Service) -> Result<()> {
        let service = open(svc, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
        if service.query_status()?.current_state != ServiceState::Stopped {
            let _ = service.stop();
        }
        service.delete()?;
        println!("removed {} (it disappears once it has stopped)", svc.name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn modes() {
        assert_eq!(parse(args("--slots 4")).unwrap(), Mode::Run(args("--slots 4")));
        assert_eq!(parse(args("--slots 4 --service")).unwrap(), Mode::Service(args("--slots 4")));
        assert_eq!(parse(args("service")).unwrap(), Mode::Help);
        assert_eq!(parse(args("service stop")).unwrap(), Mode::Manage(Manage::Stop));
        assert!(parse(args("service frobnicate")).is_err());
    }

    #[test]
    fn install_options() {
        assert_eq!(
            parse(args("service install")).unwrap(),
            Mode::Manage(Manage::Install { auto_start: true, account: Account::LocalService, args: vec![] })
        );
        assert_eq!(
            parse(args("service install --manual --account local-system -- --config c.toml --slots 2")).unwrap(),
            Mode::Manage(Manage::Install {
                auto_start: false,
                account: Account::LocalSystem,
                args: args("--config c.toml --slots 2")
            })
        );
        // Daemon options must come after `--`, so typos aren't taken as ours.
        assert!(parse(args("service install --slots 2")).is_err());
        assert!(parse(args("service install --account root")).is_err());
        assert_eq!(Account::LocalService.name(), Some("NT AUTHORITY\\LocalService"));
    }

    #[cfg(not(windows))]
    #[test]
    fn not_on_unix() {
        let svc = Service { name: "x", display_name: "x", description: "x" };
        let err = main(&svc, args("service install"), |_| Ok(())).unwrap_err().to_string();
        assert!(err.contains("systemd"), "{err}");
        assert!(main(&svc, args("--service"), |_| Ok(())).is_err());
    }
}
