use std::{path::PathBuf, sync::Arc};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use print_bridge_core::{
    config::{AgentConfig, MAX_SERVICE_PORT, MIN_REMOTE_MAX_REPORT_RETRIES, MIN_SERVICE_PORT},
    ip_whitelist::{normalize_allowed_ips, validate_allowed_ip_entry, REQUIRED_LOOPBACK_IP},
    protocol::{validate_origin, EffectivePaper},
};

use crate::{
    config_transfer::ExportConfigOptions, CliInteraction, Command, CommandError, CommandErrorKind,
    CommandResult, CommandService, ProductCommandAdapter,
};

#[derive(Debug, Parser)]
#[command(name = "print-bridge", about = "PrintBridge CLI", version)]
pub struct CliArgs {
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    Status,
    Config(ConfigArgs),
    Printer(PrinterArgs),
    /// Local queue tracking and opt-in read-only device diagnostics.
    Monitor {
        #[command(subcommand)]
        command: MonitorCommand,
    },
    Paper(PaperArgs),
    Origin(OriginArgs),
    Remote(RemoteArgs),
    /// Opt-in monitoring. Device and queue names can reveal internal information.
    Heartbeat {
        #[command(subcommand)]
        command: HeartbeatCommand,
    },
    Task(TaskArgs),
    Logs,
    TestRemote,
    TestPrint {
        /// Print three numbered alignment pages in one job.
        #[arg(long)]
        continuous: bool,
    },
    Autostart(AutostartArgs),
    App(AppArgs),
    Service(ServiceArgs),
    Ip(IpArgs),
    Doctor(DoctorArgs),
}

#[derive(Debug, Args)]
struct DoctorArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ConfigArgs {
    #[command(subcommand)]
    command: Option<ConfigCommand>,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    Export {
        path: PathBuf,
        #[arg(long, value_enum)]
        only: Vec<ExportField>,
        #[arg(long)]
        password_file: Option<PathBuf>,
        #[arg(long)]
        allow_empty_password: bool,
    },
    Import {
        path: PathBuf,
        #[arg(long)]
        password_file: Option<PathBuf>,
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        allow_empty_password: bool,
    },
    Validate {
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ExportField {
    Profiles,
    ServicePort,
    AllowedOrigins,
    AllowedIps,
    Heartbeat,
    HeartbeatToken,
    RemoteEnabled,
    RemoteUrl,
    RemoteToken,
    RemoteInterval,
    RemoteMaxRetries,
}

fn export_options(fields: &[ExportField]) -> ExportConfigOptions {
    if fields.is_empty() {
        return ExportConfigOptions::all();
    }
    ExportConfigOptions {
        profiles: fields.iter().any(|f| matches!(f, ExportField::Profiles)),
        heartbeat: fields.iter().any(|f| matches!(f, ExportField::Heartbeat)),
        heartbeat_token: fields
            .iter()
            .any(|f| matches!(f, ExportField::HeartbeatToken)),
        service_port: fields
            .iter()
            .any(|field| matches!(field, ExportField::ServicePort)),
        allowed_origins: fields
            .iter()
            .any(|field| matches!(field, ExportField::AllowedOrigins)),
        allowed_ips: fields
            .iter()
            .any(|field| matches!(field, ExportField::AllowedIps)),
        remote_enabled: fields
            .iter()
            .any(|field| matches!(field, ExportField::RemoteEnabled)),
        remote_endpoint_url: fields
            .iter()
            .any(|field| matches!(field, ExportField::RemoteUrl)),
        remote_bearer_token: fields
            .iter()
            .any(|field| matches!(field, ExportField::RemoteToken)),
        remote_poll_interval_seconds: fields
            .iter()
            .any(|field| matches!(field, ExportField::RemoteInterval)),
        remote_max_report_retries: fields
            .iter()
            .any(|field| matches!(field, ExportField::RemoteMaxRetries)),
    }
}

#[derive(Debug, Args)]
struct ServiceArgs {
    #[command(subcommand)]
    command: Option<ServiceCommand>,
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    SetPort { port: u16 },
}

#[derive(Debug, Args)]
struct IpArgs {
    #[command(subcommand)]
    command: Option<IpCommand>,
}

#[derive(Debug, Subcommand)]
enum IpCommand {
    Add { entry: String },
    Delete { entry: String },
}

#[derive(Debug, Args)]
struct AutostartArgs {
    #[command(subcommand)]
    command: Option<AutostartCommand>,
}

#[derive(Debug, Subcommand)]
enum AutostartCommand {
    Enable,
    Disable,
}

#[derive(Debug, Args)]
struct AppArgs {
    #[command(subcommand)]
    command: AppCommand,
}

#[derive(Debug, Subcommand)]
enum AppCommand {
    Language { language: String },
}

#[derive(Debug, Subcommand)]
enum MonitorCommand {
    Status {
        printer: String,
    },
    Inspect {
        printer: String,
    },
    Disable {
        printer: String,
    },
    /// Configure a local read-only endpoint. SNMPv2c sends the community in clear text.
    Bind {
        printer: String,
        endpoint: String,
        #[arg(long, default_value = "")]
        username: String,
        #[arg(long)]
        secret_file: Option<PathBuf>,
        #[arg(long)]
        test: bool,
    },
    Tracking {
        #[arg(long,action=clap::ArgAction::Set)]
        enabled: Option<bool>,
        #[arg(long,action=clap::ArgAction::Set)]
        report: Option<bool>,
    },
    Events {
        attempt_id: String,
    },
}

/// Online-only device management; credentials never appear in argv or command output.
async fn monitor(
    command: MonitorCommand,
    service: &CommandService,
) -> Result<String, CommandError> {
    use print_bridge_core::tracking::{DeviceAction, Link};
    let (printer_name, action) = match command {
        MonitorCommand::Status { printer } => (printer, DeviceAction::Refresh {}),
        MonitorCommand::Inspect { printer } => (printer, DeviceAction::Inspect {}),
        MonitorCommand::Disable { printer } => (printer, DeviceAction::Disable {}),
        MonitorCommand::Events { attempt_id } => {
            return result_json(
                service
                    .execute(Command::TrackingEvents { attempt_id })
                    .await?,
            )
        }
        MonitorCommand::Tracking { enabled, report } => {
            let expected = get_config(service).await?;
            let mut cfg = expected.clone();
            if let Some(v) = enabled {
                cfg.printing.track_jobs = v;
            }
            if let Some(v) = report {
                cfg.printing.report_job_status = v;
            }
            let result = json(
                &serde_json::json!({"track_jobs":cfg.printing.track_jobs,"report_job_status":cfg.printing.report_job_status}),
            )?;
            if enabled.is_some() || report.is_some() {
                save_config(service, cfg, expected).await?;
            }
            return Ok(result);
        }
        MonitorCommand::Bind {
            printer,
            endpoint,
            username,
            secret_file,
            test,
        } => {
            let secret = secret_file
                .map(std::fs::read_to_string)
                .transpose()
                .map_err(|_| {
                    CommandError::new(
                        CommandErrorKind::InvalidInput,
                        "cannot read device credential",
                    )
                })?
                .unwrap_or_default()
                .trim_end_matches(['\n', '\r'])
                .to_owned();
            let link = Link {
                endpoint,
                username,
                secret,
            };
            (
                printer,
                if test {
                    DeviceAction::Test { link }
                } else {
                    DeviceAction::Save { link }
                },
            )
        }
    };
    result_json(
        service
            .execute(Command::Device {
                printer_name,
                action,
            })
            .await?,
    )
}

#[derive(Debug, Args)]
struct PrinterArgs {
    #[command(subcommand)]
    command: Option<PrinterCommand>,
    printer_name: Option<String>,
}

#[derive(Debug, Subcommand)]
enum PrinterCommand {
    SetDefault { printer_name: String },
}

#[derive(Debug, Args)]
struct PaperArgs {
    #[command(subcommand)]
    command: Option<PaperCommand>,
}
#[derive(Debug, Subcommand)]
enum PaperCommand {
    Set { width: f64, height: f64 },
}

#[derive(Debug, Args)]
struct OriginArgs {
    #[command(subcommand)]
    command: Option<OriginCommand>,
}
#[derive(Debug, Subcommand)]
enum OriginCommand {
    Add { origin: String },
    Delete { origin: String },
}

#[derive(Debug, Subcommand)]
enum HeartbeatCommand {
    Set(HeartbeatOptions),
    /// Send a single test POST without persisting overrides.
    Test(HeartbeatOptions),
    Status,
    Retry,
}

#[derive(Debug, Args)]
struct HeartbeatOptions {
    #[arg(long)]
    enabled: Option<bool>,
    /// Select a separate endpoint. Omit --token-file to use no authorization.
    #[arg(long, conflicts_with = "inherit")]
    url: Option<String>,
    #[arg(long, conflicts_with = "token_file")]
    inherit: bool,
    #[arg(long, conflicts_with = "clear_token")]
    token_file: Option<std::path::PathBuf>,
    #[arg(long)]
    clear_token: bool,
    #[arg(long)]
    interval: Option<u64>,
    #[arg(long)]
    printers: Option<bool>,
    #[arg(long)]
    virtual_printers: Option<bool>,
}

/// Apply a single atomic edit to the draft used by save or test.
async fn heartbeat(
    command: HeartbeatCommand,
    service: &CommandService,
) -> Result<String, CommandError> {
    let test = matches!(command, HeartbeatCommand::Test(_));
    let opts = match command {
        HeartbeatCommand::Status => {
            let CommandResult::Heartbeat(status) =
                service.execute(Command::HeartbeatStatus).await?
            else {
                return unexpected();
            };
            let remote = get_config(service).await?.remote;
            let target = remote.resolve_heartbeat_target().ok();
            let auth = target
                .as_ref()
                .map(|t| match (t.inherited, t.token.is_some()) {
                    (_, false) => "none",
                    (true, true) => "task",
                    (false, true) => "heartbeat",
                });
            let mut details = serde_json::to_value(status).expect("heartbeat status");
            details["enabled"] = remote.heartbeat.enabled.into();
            details["authentication"] = serde_json::json!(auth);
            details["endpoint_url"] = serde_json::json!(target.map(|mut t| {
                t.url.set_query(None);
                t.url.to_string()
            }));
            return json(&details);
        }
        HeartbeatCommand::Retry => {
            service.execute(Command::RetryHeartbeat).await?;
            return Ok("heartbeat retry requested\n".into());
        }
        HeartbeatCommand::Set(v) | HeartbeatCommand::Test(v) => v,
    };
    let expected = get_config(service).await?;
    let mut config = expected.clone();
    let h = &mut config.remote.heartbeat;
    let invalid = |msg| CommandError::new(CommandErrorKind::InvalidInput, msg);
    if opts.inherit {
        h.endpoint_url = None;
        h.bearer_token = None;
    }
    if let Some(url) = opts.url {
        if url.trim().is_empty() {
            return Err(invalid("enter a heartbeat URL or use --inherit"));
        }
        h.endpoint_url = Some(url);
        h.bearer_token = None;
    }
    if opts.clear_token {
        h.bearer_token = None;
    }
    if let Some(file) = opts.token_file {
        if h.endpoint_url.is_none() {
            return Err(invalid("heartbeat token requires an explicit URL"));
        }
        h.bearer_token = Some(
            std::fs::read_to_string(file)
                .map_err(|_| invalid("cannot read heartbeat credential"))?,
        );
    }
    if let Some(v) = opts.enabled {
        h.enabled = v;
    }
    if let Some(v) = opts.interval {
        h.interval_seconds = v;
    }
    if let Some(v) = opts.printers {
        h.include_printers = v;
    }
    if let Some(v) = opts.virtual_printers {
        h.include_virtual_printers = v;
    }
    if test {
        service.execute(Command::TestHeartbeat { config }).await?;
        return Ok("heartbeat test succeeded\n".into());
    }
    save_config(service, config, expected).await?;
    Ok("heartbeat configuration updated\n".into())
}

#[derive(Debug, Args)]
struct RemoteArgs {
    #[command(subcommand)]
    command: Option<RemoteCommand>,
}
#[derive(Debug, Subcommand)]
enum RemoteCommand {
    Enable,
    Disable,
    SetUrl { url: String },
    SetToken { token: String },
    SetDeviceId { device_id: String },
    SetDeviceName { device_name: String },
    SetInterval { seconds: u64 },
    SetMaxRetries { retries: u32 },
    GenerateDeviceId,
}

#[derive(Debug, Args)]
struct TaskArgs {
    #[command(subcommand)]
    command: Option<TaskCommand>,
    job_id: Option<String>,
}
#[derive(Debug, Subcommand)]
enum TaskCommand {
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// 在初始化运行时之前处理 Clap 的帮助和版本输出。
pub fn cli_display_output_from<I, T>(args: I) -> Option<CliOutput>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    match CliArgs::try_parse_from(args) {
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            Some(CliOutput {
                stdout: error.to_string(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        _ => None,
    }
}

/// 解析并通过共享 CommandService 执行功能 CLI。
pub async fn run_cli_from<I, T>(
    args: I,
    service: Arc<CommandService>,
    product: Arc<dyn ProductCommandAdapter>,
    interaction: Arc<dyn CliInteraction>,
) -> Result<CliOutput, CommandError>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = match CliArgs::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            return Ok(CliOutput {
                stdout: error.to_string(),
                stderr: String::new(),
                exit_code: 0,
            });
        }
        Err(error) => {
            return Err(CommandError::new(
                CommandErrorKind::InvalidInput,
                error.to_string(),
            ));
        }
    };
    let (stdout, exit_code) = match cli.command {
        None => (CliArgs::command().render_long_help().to_string(), 0),
        Some(CliCommand::Doctor(args)) => {
            let report = match service
                .execute(Command::Doctor {
                    product: product.product_kind(),
                })
                .await?
            {
                CommandResult::Doctor(report) => report,
                _ => return unexpected(),
            };
            let exit_code = i32::from(report.summary.fail > 0);
            let output = if args.json {
                json(&report)?
            } else {
                doctor_text(&report)
            };
            (output, exit_code)
        }
        Some(command) => (
            execute(command, &service, product.as_ref(), interaction.as_ref()).await?,
            0,
        ),
    };
    Ok(CliOutput {
        stdout,
        stderr: String::new(),
        exit_code,
    })
}

fn doctor_text(report: &crate::DoctorReport) -> String {
    use std::fmt::Write as _;

    let mut output = String::new();
    for check in &report.checks {
        let status = match check.status {
            crate::DoctorStatus::Pass => "PASS",
            crate::DoctorStatus::Warn => "WARN",
            crate::DoctorStatus::Fail => "FAIL",
        };
        let _ = writeln!(output, "[{status}] {}: {}", check.code, check.message);
        if let Some(suggestion) = &check.suggestion {
            let _ = writeln!(output, "  suggestion: {suggestion}");
        }
    }
    let _ = writeln!(
        output,
        "summary: {} pass, {} warn, {} fail",
        report.summary.pass, report.summary.warn, report.summary.fail
    );
    output
}

async fn execute(
    command: CliCommand,
    service: &CommandService,
    product: &dyn ProductCommandAdapter,
    interaction: &dyn CliInteraction,
) -> Result<String, CommandError> {
    match command {
        CliCommand::Status => result_json(service.execute(Command::Status).await?),
        CliCommand::Config(args) => config(args, service, interaction).await,
        CliCommand::Monitor { command } => monitor(command, service).await,
        CliCommand::Printer(args) => printer(args, service).await,
        CliCommand::Paper(args) => paper(args, service).await,
        CliCommand::Origin(args) => origin(args, service).await,
        CliCommand::Heartbeat { command } => heartbeat(command, service).await,
        CliCommand::Remote(args) => remote(args, service).await,
        CliCommand::Task(args) => task(args, service).await,
        CliCommand::Logs => result_json(service.execute(Command::GetLogs).await?),
        CliCommand::TestRemote => {
            let config = get_config(service).await?;
            service
                .execute(Command::TestRemoteConnection { config })
                .await?;
            Ok("remote connection succeeded\n".into())
        }
        CliCommand::TestPrint { continuous } => {
            let config = get_config(service).await?;
            service
                .execute(Command::test_print(config, continuous))
                .await?;
            Ok("test page submitted\n".into())
        }
        CliCommand::Autostart(args) => match args.command {
            None => json(&serde_json::json!({
                "enabled": product.autostart_status().await?
            })),
            Some(AutostartCommand::Enable) => {
                product.set_autostart(true).await?;
                Ok("autostart enabled\n".into())
            }
            Some(AutostartCommand::Disable) => {
                product.set_autostart(false).await?;
                Ok("autostart disabled\n".into())
            }
        },
        CliCommand::App(args) => match args.command {
            AppCommand::Language { language } => {
                if !matches!(language.as_str(), "zh-CN" | "en") {
                    return Err(CommandError::new(
                        CommandErrorKind::InvalidInput,
                        "language must be zh-CN or en",
                    ));
                }
                product.set_language(&language).await?;
                Ok(
                    "application language updated; restart the GUI if it is currently open\n"
                        .into(),
                )
            }
        },
        CliCommand::Service(args) => service_config(args, service).await,
        CliCommand::Ip(args) => ip(args, service).await,
        CliCommand::Doctor(_) => unreachable!("doctor is handled before shared execution"),
    }
}

async fn config(
    args: ConfigArgs,
    service: &CommandService,
    interaction: &dyn CliInteraction,
) -> Result<String, CommandError> {
    match args.command {
        None => {
            let mut config = get_config(service).await?;
            config.remote = config.remote.redacted();
            result_json(CommandResult::Config(Box::new(config)))
        }
        Some(ConfigCommand::Validate { path }) => {
            service.execute(Command::ValidateConfig { path }).await?;
            Ok("configuration is valid\n".into())
        }
        Some(ConfigCommand::Export {
            path,
            only,
            password_file,
            allow_empty_password,
        }) => {
            let options = export_options(&only);
            if options.heartbeat_token && !options.heartbeat {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "--only heartbeat-token requires --only heartbeat",
                ));
            }
            let password = export_password(password_file.as_deref(), interaction)?;
            let config = get_config(service).await?;
            if password.is_empty()
                && ((options.remote_bearer_token && config.remote.bearer_token.is_some())
                    || (options.heartbeat
                        && options.heartbeat_token
                        && config.remote.heartbeat.bearer_token.is_some()))
            {
                approve_empty_password(allow_empty_password, interaction)?;
            }
            service
                .execute(Command::ExportConfig {
                    path,
                    password,
                    options,
                })
                .await?;
            Ok("configuration exported\n".into())
        }
        Some(ConfigCommand::Import {
            path,
            password_file,
            preview,
            yes,
            allow_empty_password,
        }) => {
            if !interaction.is_interactive() && (password_file.is_none() || (!preview && !yes)) {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "non-interactive import requires --password-file and --yes",
                ));
            }
            let password = import_password(password_file.as_deref(), interaction)?;
            if password.is_empty() && !interaction.is_interactive() && !allow_empty_password {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "empty password requires --allow-empty-password",
                ));
            }
            let import_preview = match service
                .execute(Command::PreviewConfigImport {
                    replace_profile_bindings: false,
                    path: path.clone(),
                    password: password.clone(),
                })
                .await?
            {
                CommandResult::ImportPreview(preview) => preview,
                _ => return unexpected(),
            };
            let rendered = json(&import_preview)?;
            if preview {
                return Ok(rendered);
            }
            if !yes && !interaction.confirm("Apply these configuration changes?")? {
                return Ok(rendered + "import cancelled\n");
            }
            service
                .execute(Command::ImportConfig {
                    replace_profile_bindings: false,
                    path,
                    password,
                    expected_file_hash: import_preview.file_hash,
                })
                .await?;
            Ok(rendered + "configuration imported\n")
        }
    }
}

fn export_password(
    password_file: Option<&std::path::Path>,
    interaction: &dyn CliInteraction,
) -> Result<String, CommandError> {
    if let Some(path) = password_file {
        return read_password_file(path);
    }
    if !interaction.is_interactive() {
        return Err(CommandError::new(
            CommandErrorKind::InvalidInput,
            "non-interactive export requires --password-file",
        ));
    }
    let password = interaction.read_password("Password: ")?;
    let confirmation = interaction.read_password("Confirm password: ")?;
    if password != confirmation {
        return Err(CommandError::new(
            CommandErrorKind::InvalidInput,
            "passwords do not match",
        ));
    }
    Ok(password)
}

fn import_password(
    password_file: Option<&std::path::Path>,
    interaction: &dyn CliInteraction,
) -> Result<String, CommandError> {
    match password_file {
        Some(path) => read_password_file(path),
        None if interaction.is_interactive() => interaction.read_password("Password: "),
        None => Err(CommandError::new(
            CommandErrorKind::InvalidInput,
            "non-interactive import requires --password-file",
        )),
    }
}

fn read_password_file(path: &std::path::Path) -> Result<String, CommandError> {
    let mut bytes = std::fs::read(path).map_err(|error| {
        CommandError::new(
            CommandErrorKind::Runtime,
            format!("cannot read password file: {error}"),
        )
    })?;
    if bytes.ends_with(b"\r\n") {
        bytes.truncate(bytes.len() - 2);
    } else if bytes.ends_with(b"\n") {
        bytes.truncate(bytes.len() - 1);
    }
    String::from_utf8(bytes).map_err(|_| {
        CommandError::new(
            CommandErrorKind::InvalidInput,
            "password file must contain valid UTF-8",
        )
    })
}

fn approve_empty_password(
    explicitly_allowed: bool,
    interaction: &dyn CliInteraction,
) -> Result<(), CommandError> {
    if explicitly_allowed {
        return Ok(());
    }
    if interaction.is_interactive()
        && interaction
            .confirm("The export contains a bearer token and uses an empty password. Continue?")?
    {
        return Ok(());
    }
    Err(CommandError::new(
        CommandErrorKind::InvalidInput,
        "empty password with bearer token requires explicit confirmation or --allow-empty-password",
    ))
}

async fn service_config(
    args: ServiceArgs,
    service: &CommandService,
) -> Result<String, CommandError> {
    let expected = get_config(service).await?;
    let mut config = expected.clone();
    match args.command {
        None => json(&config.service),
        Some(ServiceCommand::SetPort { port }) => {
            if !(MIN_SERVICE_PORT..=MAX_SERVICE_PORT).contains(&port) {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    format!(
                        "service port must be between {MIN_SERVICE_PORT} and {MAX_SERVICE_PORT}"
                    ),
                ));
            }
            if port != config.service.port {
                std::net::TcpListener::bind(("0.0.0.0", port))
                    .map(drop)
                    .map_err(|_| {
                        CommandError::new(
                            CommandErrorKind::Conflict,
                            format!("service port {port} is already occupied"),
                        )
                    })?;
            }
            config.service.port = port;
            save_config(service, config, expected).await?;
            Ok("service port updated; restart the agent to apply it\n".into())
        }
    }
}

async fn ip(args: IpArgs, service: &CommandService) -> Result<String, CommandError> {
    let expected = get_config(service).await?;
    let mut config = expected.clone();
    match args.command {
        None => return json(&config.security.allowed_ips),
        Some(IpCommand::Add { entry }) => {
            validate_allowed_ip_entry(&entry)
                .map_err(|error| CommandError::new(CommandErrorKind::InvalidInput, error))?;
            config.security.allowed_ips.push(entry);
            config.security.allowed_ips = normalize_allowed_ips(config.security.allowed_ips);
        }
        Some(IpCommand::Delete { entry }) => {
            if entry.trim() == REQUIRED_LOOPBACK_IP {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    format!("{REQUIRED_LOOPBACK_IP} is required and cannot be deleted"),
                ));
            }
            config
                .security
                .allowed_ips
                .retain(|item| item != entry.trim());
            config.security.allowed_ips = normalize_allowed_ips(config.security.allowed_ips);
        }
    }
    save_config(service, config, expected).await?;
    Ok("allowed IPs updated\n".into())
}

async fn printer(args: PrinterArgs, service: &CommandService) -> Result<String, CommandError> {
    match (args.command, args.printer_name) {
        (Some(PrinterCommand::SetDefault { printer_name }), None) => {
            let expected = get_config(service).await?;
            let mut config = expected.clone();
            config.printing.default_printer = Some(printer_name);
            save_config(service, config, expected).await?;
            Ok("default printer updated\n".into())
        }
        (None, name) => match service.execute(Command::ListPrinters).await? {
            CommandResult::Printers(printers) => match name {
                Some(name) => json(
                    &printers
                        .into_iter()
                        .find(|item| item.name == name)
                        .ok_or_else(|| {
                            CommandError::new(CommandErrorKind::InvalidInput, "printer not found")
                        })?,
                ),
                None => json(&printers),
            },
            _ => unexpected(),
        },
        _ => Err(CommandError::new(
            CommandErrorKind::InvalidInput,
            "invalid printer command",
        )),
    }
}

async fn paper(args: PaperArgs, service: &CommandService) -> Result<String, CommandError> {
    match args.command {
        Some(PaperCommand::Set { width, height }) => {
            if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "paper dimensions must be positive finite numbers",
                ));
            }
            let expected = get_config(service).await?;
            let mut config = expected.clone();
            config.printing.default_paper = Some(EffectivePaper {
                width_mm: width,
                height_mm: height,
            });
            save_config(service, config, expected).await?;
            Ok("default paper updated\n".into())
        }
        None => {
            let config = get_config(service).await?;
            let printer_name = config.printing.default_printer.ok_or_else(|| {
                CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "default printer is not configured",
                )
            })?;
            result_json(
                service
                    .execute(Command::ListPapers { printer_name })
                    .await?,
            )
        }
    }
}

async fn origin(args: OriginArgs, service: &CommandService) -> Result<String, CommandError> {
    let expected = get_config(service).await?;
    let mut config = expected.clone();
    match args.command {
        None => return json(&config.security.allowed_origins),
        Some(OriginCommand::Add { origin }) => {
            validate_origin(&origin).map_err(|error| {
                CommandError::new(CommandErrorKind::InvalidInput, error.to_string())
            })?;
            if !config.security.allowed_origins.contains(&origin) {
                config.security.allowed_origins.push(origin);
            }
        }
        Some(OriginCommand::Delete { origin }) => config
            .security
            .allowed_origins
            .retain(|item| item != &origin),
    }
    save_config(service, config, expected).await?;
    Ok("allowed origins updated\n".into())
}

async fn remote(args: RemoteArgs, service: &CommandService) -> Result<String, CommandError> {
    let expected = get_config(service).await?;
    let mut config = expected.clone();
    match args.command {
        None => return json(&config.remote.redacted()),
        Some(RemoteCommand::Enable) => config.remote.enabled = true,
        Some(RemoteCommand::Disable) => config.remote.enabled = false,
        Some(RemoteCommand::SetUrl { url }) => {
            let parsed = url::Url::parse(&url).map_err(|error| {
                CommandError::new(CommandErrorKind::InvalidInput, error.to_string())
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    "remote URL must use http or https",
                ));
            }
            if config.remote.endpoint_url.as_deref() != Some(url.as_str()) {
                config.remote.bearer_token = None;
            }
            config.remote.endpoint_url = Some(url);
        }
        Some(RemoteCommand::SetToken { token }) => config.remote.bearer_token = Some(token),
        Some(RemoteCommand::SetDeviceId { device_id }) => config.remote.device_id = Some(device_id),
        Some(RemoteCommand::SetDeviceName { device_name }) => {
            config.remote.device_name = Some(device_name)
        }
        Some(RemoteCommand::SetInterval { seconds }) => {
            config.remote.poll_interval_seconds = seconds
        }
        Some(RemoteCommand::SetMaxRetries { retries }) => {
            if retries < MIN_REMOTE_MAX_REPORT_RETRIES {
                return Err(CommandError::new(
                    CommandErrorKind::InvalidInput,
                    format!("max retries must be at least {MIN_REMOTE_MAX_REPORT_RETRIES}"),
                ));
            }
            config.remote.max_report_retries = retries;
        }
        Some(RemoteCommand::GenerateDeviceId) => {
            config.remote.device_id = Some(uuid::Uuid::now_v7().to_string());
        }
    }
    save_config(service, config, expected).await?;
    Ok("remote configuration updated\n".into())
}

async fn task(args: TaskArgs, service: &CommandService) -> Result<String, CommandError> {
    match args.command {
        Some(TaskCommand::Clear) => {
            service.execute(Command::ClearTaskHistory).await?;
            Ok("task history cleared\n".into())
        }
        None => match args.job_id {
            Some(job_id) => result_json(
                service
                    .execute(Command::GetTaskHistoryEvents {
                        job_id,
                        attempt_id: None,
                    })
                    .await?,
            ),
            None => result_json(service.execute(Command::GetTaskHistory).await?),
        },
    }
}

async fn get_config(service: &CommandService) -> Result<AgentConfig, CommandError> {
    match service.execute(Command::GetConfig).await? {
        CommandResult::Config(config) => Ok(*config),
        _ => unexpected(),
    }
}

/// Do not overwrite settings changed while this command was preparing its edit.
async fn save_config(
    service: &CommandService,
    config: AgentConfig,
    expected: AgentConfig,
) -> Result<(), CommandError> {
    match service
        .execute(Command::SaveConfigIfCurrent {
            config: Box::new(config),
            expected: Box::new(expected),
        })
        .await?
    {
        CommandResult::Config(_) => Ok(()),
        _ => unexpected(),
    }
}

fn result_json(result: CommandResult) -> Result<String, CommandError> {
    json(&result)
}
fn json<T: serde::Serialize>(value: &T) -> Result<String, CommandError> {
    serde_json::to_string_pretty(value)
        .map(|value| value + "\n")
        .map_err(|error| CommandError::new(CommandErrorKind::Runtime, error.to_string()))
}
fn unexpected<T>() -> Result<T, CommandError> {
    Err(CommandError::new(
        CommandErrorKind::Runtime,
        "command returned an unexpected result",
    ))
}
