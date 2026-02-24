use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use clap::{Args, Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use uuid::Uuid;

const DEFAULT_HEARTBEAT_MINUTES: u64 = 5;

#[derive(Parser, Debug)]
#[command(name = "fritz")]
#[command(about = "Orchestrate Juliet runs from JulietScript specs")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Build a JulietScript spec from one or more source files and lint it.
    Init(InitArgs),

    /// Start a background Fritz heartbeat loop for a Juliet role.
    Run(RunArgs),

    /// List active Fritz background runs.
    List,

    /// Stop a running Fritz by id.
    Kill(KillArgs),

    /// Resume a halted Fritz run with explicit operator direction.
    #[command(name = "resume-with-direction")]
    ResumeWithDirection(ResumeWithDirectionArgs),

    #[command(hide = true, name = "orchestrate")]
    Orchestrate(OrchestrateArgs),
}

#[derive(Args, Debug)]
struct InitArgs {
    /// Source files to assemble into a JulietScript plan.
    #[arg(long = "file", required = true)]
    files: Vec<PathBuf>,

    /// Operator intent used to seed preflight policy text.
    #[arg(long)]
    prompt: String,

    /// Required operator email stored in JulietScript globals.
    #[arg(long = "operator-email", required = true)]
    operator_email: String,

    /// Optional output path for generated JulietScript file.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct RunArgs {
    /// Juliet role name.
    juliet_role: String,

    /// Literal keyword to mirror `fritz run <role> with <file>`.
    #[arg(value_parser = clap::builder::PossibleValuesParser::new(["with"]))]
    with_keyword: String,

    /// JulietScript file path.
    julietscript_file: PathBuf,

    /// Heartbeat interval in minutes.
    #[arg(long, default_value_t = DEFAULT_HEARTBEAT_MINUTES)]
    heartbeat_minutes: u64,
}

#[derive(Args, Debug)]
struct KillArgs {
    fritz_id: String,
}

#[derive(Args, Debug)]
struct ResumeWithDirectionArgs {
    /// Direction text that Fritz should pass back to Juliet before resuming heartbeats.
    direction: String,

    /// Optional run id when multiple runs are waiting on operator direction.
    #[arg(long)]
    run_id: Option<String>,
}

#[derive(Args, Debug)]
struct OrchestrateArgs {
    #[arg(long)]
    run_id: String,

    #[arg(long)]
    workspace: PathBuf,

    #[arg(long, default_value_t = false)]
    once: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunRecord {
    id: String,
    workspace: PathBuf,
    role: String,
    julietscript_file: PathBuf,
    heartbeat_seconds: u64,
    pid: u32,
    status: String,
    started_at: String,
    last_heartbeat: Option<String>,
    stopped_at: Option<String>,
    juliet_resume_id: Option<String>,
    last_error: Option<String>,
    #[serde(default)]
    halted_at: Option<String>,
    #[serde(default)]
    pending_operator_request: Option<String>,
    #[serde(default)]
    queued_operator_direction: Option<String>,
}

#[derive(Debug, Clone)]
struct ToolCommand {
    name: &'static str,
    base: Vec<String>,
    help_output: String,
}

#[derive(Debug)]
struct CommandResult {
    status_code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Debug)]
struct RuntimeTools {
    juliet: ToolCommand,
    juliet_exec_help: String,
    linter: ToolCommand,
    linter_help: String,
    codex: ToolCommand,
}

#[derive(Debug)]
struct JulietExecResult {
    text: String,
    resume_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
enum DecisionAction {
    NoAction,
    Respond,
    Halt,
}

#[derive(Debug, Clone, Copy)]
enum RoleInitOutcome {
    Initialized,
    AlreadyExists,
}

#[derive(Debug)]
struct CodexDecision {
    intent: String,
    action: DecisionAction,
    message: String,
}

#[derive(Debug, Clone)]
enum HeartbeatOutcome {
    Continue,
    Halt { request: String, intent: String },
}

#[derive(Debug)]
struct ArtifactGroup {
    phase_number: Option<u32>,
    semantic_key: String,
    files: Vec<PathBuf>,
    first_index: usize,
}

struct TimestampLogger {
    file: File,
}

impl TimestampLogger {
    fn new(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create log directory {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open log file {}", path.display()))?;
        Ok(Self { file })
    }

    fn log(&mut self, message: impl AsRef<str>) -> Result<()> {
        let text = message.as_ref();
        for line in text.split('\n') {
            writeln!(self.file, "{} {}", now_rfc3339(), line)
                .context("failed to write log line")?;
        }
        self.file.flush().context("failed to flush log file")?;
        Ok(())
    }
}

impl ToolCommand {
    fn render_command(&self, extra_args: &[String]) -> String {
        let mut all_parts = Vec::new();
        for part in &self.base {
            all_parts.push(shell_quote(part));
        }
        for part in extra_args {
            all_parts.push(shell_quote(part));
        }
        all_parts.join(" ")
    }

    fn run_capture(&self, cwd: &Path, extra_args: &[String]) -> Result<CommandResult> {
        if self.base.is_empty() {
            bail!("tool {} has empty command", self.name);
        }
        let mut cmd = Command::new(&self.base[0]);
        cmd.args(&self.base[1..]);
        cmd.args(extra_args);
        cmd.current_dir(cwd);
        let output = cmd.output().with_context(|| {
            format!(
                "failed to execute {} command: {}",
                self.name,
                self.render_command(extra_args)
            )
        })?;

        Ok(CommandResult {
            status_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init(args) => cmd_init(args),
        Commands::Run(args) => cmd_run(args),
        Commands::List => cmd_list(),
        Commands::Kill(args) => cmd_kill(args),
        Commands::ResumeWithDirection(args) => cmd_resume_with_direction(args),
        Commands::Orchestrate(args) => cmd_orchestrate(args),
    }
}

fn cmd_init(args: InitArgs) -> Result<()> {
    let workspace = env::current_dir().context("failed to resolve current directory")?;
    ensure_fritz_layout(&workspace)?;

    let canonical_files = canonicalize_existing_paths(&workspace, &args.files)?;
    let groups = group_source_files(&canonical_files)?;

    let output_path = match args.output {
        Some(path) => make_absolute_in_workspace(&workspace, &path),
        None => default_script_output_path(&workspace, &args.prompt),
    };

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let linter = discover_linter_tool(&workspace)?;
    verify_linter_help(&linter.help_output)?;
    let codex = discover_codex_tool(&workspace)?;
    verify_codex_help(&codex.help_output)?;

    let example_script = load_julietscript_example(&workspace, &linter)?;
    let generated_script = generate_julietscript_with_exec(
        &workspace,
        &codex,
        &example_script,
        &args.prompt,
        &args.operator_email,
        &canonical_files,
        &groups,
        &output_path,
    )?;
    let script_text = enforce_operator_email_global(&generated_script, &args.operator_email);

    fs::write(&output_path, script_text)
        .with_context(|| format!("failed to write {}", output_path.display()))?;

    lint_julietscript(&workspace, &linter, &output_path)?;

    println!(
        "Generated via codex exec and linted JulietScript: {}",
        output_path.display()
    );
    Ok(())
}

fn cmd_run(args: RunArgs) -> Result<()> {
    let workspace = env::current_dir().context("failed to resolve current directory")?;
    ensure_fritz_layout(&workspace)?;

    let script_path = make_absolute_in_workspace(&workspace, &args.julietscript_file);
    let script_path = fs::canonicalize(&script_path)
        .with_context(|| format!("julietscript file not found: {}", script_path.display()))?;

    let heartbeat_seconds = args.heartbeat_minutes.saturating_mul(60).max(1);

    let linter = discover_linter_tool(&workspace)?;
    verify_linter_help(&linter.help_output)?;
    lint_julietscript(&workspace, &linter, &script_path)?;

    let existing = load_run_records(&workspace)?;
    let paused_runs: Vec<_> = existing
        .iter()
        .filter(|record| record.status == "paused_waiting_operator")
        .collect();
    if paused_runs.is_empty() {
        clear_needs_from_operator(&workspace)?;
    }

    if let Some(paused_same_role) = paused_runs
        .into_iter()
        .find(|record| record.role == args.juliet_role)
    {
        println!(
            "Role '{}' is halted and waiting for operator direction (run id: {}).",
            paused_same_role.role, paused_same_role.id
        );
        println!(
            "Use `fritz resume-with-direction \"<DIRECTION>\" --run-id {}`.",
            paused_same_role.id
        );
        return Ok(());
    }

    if let Some(active) = existing
        .into_iter()
        .find(|record| record.role == args.juliet_role && is_process_alive(record.pid))
    {
        println!(
            "A Fritz run is already active for role '{}' (id: {}, pid: {}).",
            active.role, active.id, active.pid
        );
        println!(
            "Use `fritz list` to inspect, or `fritz kill {}` to stop it.",
            active.id
        );
        return Ok(());
    }

    let juliet = discover_juliet_tool(&workspace)?;
    verify_juliet_help(&juliet.help_output)?;
    match ensure_juliet_role_initialized(&workspace, &juliet, &args.juliet_role)? {
        RoleInitOutcome::Initialized => {
            println!("Initialized Juliet role '{}'.", args.juliet_role);
        }
        RoleInitOutcome::AlreadyExists => {
            println!("Juliet role '{}' already exists.", args.juliet_role);
        }
    }

    let run_id = Uuid::new_v4().to_string();
    let run_file = run_record_path(&workspace, &run_id);
    let mut record = RunRecord {
        id: run_id.clone(),
        workspace: workspace.clone(),
        role: args.juliet_role,
        julietscript_file: script_path,
        heartbeat_seconds,
        pid: 0,
        status: "starting".to_string(),
        started_at: now_rfc3339(),
        last_heartbeat: None,
        stopped_at: None,
        juliet_resume_id: None,
        last_error: None,
        halted_at: None,
        pending_operator_request: None,
        queued_operator_direction: None,
    };

    write_run_record(&run_file, &record)?;
    clear_needs_from_operator(&workspace)?;

    record.pid = spawn_orchestrator_process(&workspace, &run_id)?;
    record.status = "running".to_string();
    write_run_record(&run_file, &record)?;

    println!("Started Fritz run {} (pid {}).", run_id, record.pid);
    println!("Log file: {}", run_log_path(&workspace, &run_id).display());
    Ok(())
}

fn cmd_resume_with_direction(args: ResumeWithDirectionArgs) -> Result<()> {
    let workspace = env::current_dir().context("failed to resolve current directory")?;
    ensure_fritz_layout(&workspace)?;

    let needs = read_needs_from_operator(&workspace)?;
    if needs.trim().is_empty() {
        bail!("No pending operator request in .fritz/needs_from_operator.md");
    }

    let runs = load_run_records(&workspace)?;
    let mut paused: Vec<RunRecord> = runs
        .into_iter()
        .filter(|record| record.status == "paused_waiting_operator")
        .collect();

    if paused.is_empty() {
        bail!("No paused Fritz run is waiting for operator direction");
    }

    let selected = if let Some(run_id) = args.run_id {
        paused
            .into_iter()
            .find(|record| record.id == run_id)
            .with_context(|| format!("No paused run found for id {}", run_id))?
    } else if paused.len() == 1 {
        paused.remove(0)
    } else {
        let ids = paused
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "Multiple runs are paused ({}). Re-run with --run-id <id>.",
            ids
        );
    };

    if is_process_alive(selected.pid) {
        bail!(
            "Run {} appears active (pid {}). Stop it before resuming.",
            selected.id,
            selected.pid
        );
    }

    let run_file = run_record_path(&workspace, &selected.id);
    let mut record = selected;
    record.queued_operator_direction = Some(args.direction);
    record.status = "running".to_string();
    record.stopped_at = None;
    record.last_error = None;
    write_run_record(&run_file, &record)?;
    clear_needs_from_operator(&workspace)?;

    record.pid = spawn_orchestrator_process(&workspace, &record.id)?;
    write_run_record(&run_file, &record)?;

    println!(
        "Resumed Fritz run {} (pid {}) with operator direction.",
        record.id, record.pid
    );
    println!(
        "Log file: {}",
        run_log_path(&workspace, &record.id).display()
    );
    Ok(())
}

fn spawn_orchestrator_process(workspace: &Path, run_id: &str) -> Result<u32> {
    let current_exe = env::current_exe().context("failed to resolve current executable")?;
    let mut command = Command::new(current_exe);
    command
        .arg("orchestrate")
        .arg("--run-id")
        .arg(run_id)
        .arg("--workspace")
        .arg(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(workspace);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = command
        .spawn()
        .context("failed to start background orchestrator")?;
    Ok(child.id())
}

fn cmd_list() -> Result<()> {
    let workspace = env::current_dir().context("failed to resolve current directory")?;
    ensure_fritz_layout(&workspace)?;

    let runs = load_run_records(&workspace)?;
    let mut running = Vec::new();
    let mut paused = Vec::new();
    for mut record in runs {
        if is_process_alive(record.pid) {
            running.push(record);
            continue;
        }

        if record.status == "paused_waiting_operator" {
            paused.push(record);
            continue;
        }

        if record.status == "running" {
            record.status = "stopped".to_string();
            if record.stopped_at.is_none() {
                record.stopped_at = Some(now_rfc3339());
            }
            let path = run_record_path(&workspace, &record.id);
            write_run_record(&path, &record)?;
        }
    }

    if running.is_empty() {
        println!("No running fritzes.");
    } else {
        let headers = ["id", "pid", "role", "heartbeat", "started", "script"];
        let rows: Vec<[String; 6]> = running
            .into_iter()
            .map(|run| {
                [
                    run.id,
                    run.pid.to_string(),
                    run.role,
                    format!("{}s", run.heartbeat_seconds),
                    run.started_at,
                    run.julietscript_file.display().to_string(),
                ]
            })
            .collect();

        let mut widths = headers.map(str::len);
        for row in &rows {
            for (idx, value) in row.iter().enumerate() {
                widths[idx] = widths[idx].max(value.chars().count());
            }
        }

        let separator = format!(
            "|{}|",
            widths
                .iter()
                .map(|width| format!(" {} ", "-".repeat(*width)))
                .collect::<Vec<_>>()
                .join("|")
        );

        println!(
            "| {:<id_width$} | {:<pid_width$} | {:<role_width$} | {:<heartbeat_width$} | {:<started_width$} | {:<script_width$} |",
            headers[0],
            headers[1],
            headers[2],
            headers[3],
            headers[4],
            headers[5],
            id_width = widths[0],
            pid_width = widths[1],
            role_width = widths[2],
            heartbeat_width = widths[3],
            started_width = widths[4],
            script_width = widths[5],
        );
        println!("{separator}");

        for row in rows {
            println!(
                "| {:<id_width$} | {:<pid_width$} | {:<role_width$} | {:<heartbeat_width$} | {:<started_width$} | {:<script_width$} |",
                row[0],
                row[1],
                row[2],
                row[3],
                row[4],
                row[5],
                id_width = widths[0],
                pid_width = widths[1],
                role_width = widths[2],
                heartbeat_width = widths[3],
                started_width = widths[4],
                script_width = widths[5],
            );
        }
    }

    if !paused.is_empty() {
        println!();
        println!("Paused waiting for operator direction:");
        for record in paused {
            println!(
                "- id={} role={} halted_at={} needs_file={}",
                record.id,
                record.role,
                record.halted_at.unwrap_or_else(|| "unknown".to_string()),
                needs_from_operator_path(&workspace).display()
            );
        }
    }

    Ok(())
}

fn cmd_kill(args: KillArgs) -> Result<()> {
    let workspace = env::current_dir().context("failed to resolve current directory")?;
    ensure_fritz_layout(&workspace)?;

    let run_file = run_record_path(&workspace, &args.fritz_id);
    let mut record = read_run_record(&run_file)?;

    if !is_process_alive(record.pid) {
        record.status = "stopped".to_string();
        record.stopped_at = Some(now_rfc3339());
        record.pending_operator_request = None;
        record.queued_operator_direction = None;
        write_run_record(&run_file, &record)?;
        clear_needs_if_no_paused_runs(&workspace)?;
        println!(
            "Fritz {} is not running (pid {}). Marked as stopped.",
            record.id, record.pid
        );
        return Ok(());
    }

    let status = Command::new("kill")
        .arg(record.pid.to_string())
        .status()
        .context("failed to execute kill command")?;

    if !status.success() {
        bail!("failed to stop fritz {} (pid {})", record.id, record.pid);
    }

    record.status = "stopped".to_string();
    record.stopped_at = Some(now_rfc3339());
    record.pending_operator_request = None;
    record.queued_operator_direction = None;
    write_run_record(&run_file, &record)?;
    clear_needs_if_no_paused_runs(&workspace)?;

    println!("Stopped fritz {} (pid {}).", record.id, record.pid);
    Ok(())
}

fn cmd_orchestrate(args: OrchestrateArgs) -> Result<()> {
    let workspace = fs::canonicalize(&args.workspace)
        .with_context(|| format!("failed to resolve workspace {}", args.workspace.display()))?;
    ensure_fritz_layout(&workspace)?;

    let run_file = run_record_path(&workspace, &args.run_id);
    let mut record = read_run_record(&run_file)?;
    let log_path = run_log_path(&workspace, &record.id);
    let mut logger = TimestampLogger::new(&log_path)?;

    logger.log(format!(
        "Starting orchestrator for run {} (pid {})",
        record.id,
        std::process::id()
    ))?;

    record.pid = std::process::id();
    record.status = "running".to_string();
    write_run_record(&run_file, &record)?;

    let orchestration_result: Result<()> = (|| {
        let tools = introspect_runtime_tools(&workspace, &mut logger)?;
        lint_julietscript_with_logging(
            &workspace,
            &tools.linter,
            &record.julietscript_file,
            &mut logger,
        )?;
        let spec_text = fs::read_to_string(&record.julietscript_file).with_context(|| {
            format!(
                "failed to read julietscript file {}",
                record.julietscript_file.display()
            )
        })?;

        if let Some(direction) = record.queued_operator_direction.take() {
            logger.log(format!(
                "Applying queued operator direction before heartbeat: {}",
                summarize_for_log(&direction, 220)
            ))?;
            let send_result = send_message_to_juliet(
                &workspace,
                &tools.juliet,
                &record,
                &direction,
                &mut logger,
            )?;
            if let Some(resume_id) = send_result.resume_id {
                record.juliet_resume_id = Some(resume_id);
            }
            record.pending_operator_request = None;
            write_run_record(&run_file, &record)?;
        }

        loop {
            record.last_heartbeat = Some(now_rfc3339());
            write_run_record(&run_file, &record)?;

            match run_heartbeat_once(&workspace, &tools, &spec_text, &mut record, &mut logger) {
                Ok(HeartbeatOutcome::Continue) => {}
                Ok(HeartbeatOutcome::Halt { request, intent }) => {
                    let halted_at = now_rfc3339();
                    logger.log(format!(
                        "Halting heartbeat loop from JulietScript decision. intent='{}'",
                        intent
                    ))?;
                    let needs_text = format_needs_request(&record, &request, &halted_at);
                    write_needs_from_operator(&workspace, &needs_text)?;

                    record.status = "paused_waiting_operator".to_string();
                    record.halted_at = Some(halted_at.clone());
                    record.stopped_at = Some(halted_at);
                    record.pending_operator_request = Some(request);
                    record.queued_operator_direction = None;
                    write_run_record(&run_file, &record)?;
                    break;
                }
                Err(err) => {
                    let err_text = format!("Heartbeat failed: {err:#}");
                    logger.log(&err_text)?;
                    record.last_error = Some(err_text);
                    write_run_record(&run_file, &record)?;
                }
            }

            if args.once {
                logger.log("Single-iteration mode complete; exiting.")?;
                break;
            }

            logger.log(format!(
                "Sleeping {} seconds before next heartbeat.",
                record.heartbeat_seconds
            ))?;
            thread::sleep(Duration::from_secs(record.heartbeat_seconds));
        }

        Ok(())
    })();

    match orchestration_result {
        Ok(()) => {
            if record.status != "paused_waiting_operator" {
                record.status = "stopped".to_string();
                record.stopped_at = Some(now_rfc3339());
                clear_needs_if_no_paused_runs(&workspace)?;
            }
            write_run_record(&run_file, &record)?;
            logger.log("Orchestrator exiting cleanly.")?;
            Ok(())
        }
        Err(err) => {
            let fatal = format!("Fatal orchestrator error: {err:#}");
            let _ = logger.log(&fatal);
            record.status = "error".to_string();
            record.last_error = Some(fatal);
            record.stopped_at = Some(now_rfc3339());
            let _ = write_run_record(&run_file, &record);
            let _ = clear_needs_if_no_paused_runs(&workspace);
            Err(err)
        }
    }
}

fn run_heartbeat_once(
    workspace: &Path,
    tools: &RuntimeTools,
    spec_text: &str,
    record: &mut RunRecord,
    logger: &mut TimestampLogger,
) -> Result<HeartbeatOutcome> {
    logger.log("Heartbeat start.")?;

    let status_result = query_juliet_status(workspace, &tools.juliet, record, logger)?;
    logger.log(format!(
        "Juliet status text ({} chars): {}",
        status_result.text.len(),
        summarize_for_log(&status_result.text, 300)
    ))?;

    if let Some(resume_id) = status_result.resume_id {
        record.juliet_resume_id = Some(resume_id);
    }

    let codex_decision = ask_codex_for_decision(
        workspace,
        tools,
        spec_text,
        record,
        &status_result.text,
        logger,
    )?;

    logger.log(format!(
        "Codex decision => intent='{}', action='{}'",
        codex_decision.intent,
        match codex_decision.action {
            DecisionAction::NoAction => "NO_ACTION",
            DecisionAction::Respond => "RESPOND",
            DecisionAction::Halt => "HALT",
        }
    ))?;

    match codex_decision.action {
        DecisionAction::NoAction => {
            logger.log(format!(
                "No response sent to Juliet. Reason: {}",
                codex_decision.message
            ))?;
            logger.log("Heartbeat complete.")?;
            Ok(HeartbeatOutcome::Continue)
        }
        DecisionAction::Respond => {
            let send_result = send_message_to_juliet(
                workspace,
                &tools.juliet,
                record,
                &codex_decision.message,
                logger,
            )?;

            if let Some(resume_id) = send_result.resume_id {
                record.juliet_resume_id = Some(resume_id);
            }

            logger.log(format!(
                "Sent message to Juliet ({} chars). Juliet reply summary: {}",
                codex_decision.message.len(),
                summarize_for_log(&send_result.text, 220)
            ))?;
            logger.log("Heartbeat complete.")?;
            Ok(HeartbeatOutcome::Continue)
        }
        DecisionAction::Halt => {
            logger.log(format!(
                "HALT requested by decision engine: {}",
                codex_decision.message
            ))?;
            Ok(HeartbeatOutcome::Halt {
                request: codex_decision.message,
                intent: codex_decision.intent,
            })
        }
    }
}

fn query_juliet_status(
    workspace: &Path,
    juliet: &ToolCommand,
    record: &RunRecord,
    logger: &mut TimestampLogger,
) -> Result<JulietExecResult> {
    let mut exec_args = vec![
        "exec".to_string(),
        "--project".to_string(),
        record.role.clone(),
        "--json".to_string(),
    ];

    if let Some(resume_id) = &record.juliet_resume_id {
        exec_args.push("--continue".to_string());
        exec_args.push(resume_id.clone());
    }

    exec_args.push("codex".to_string());
    exec_args.push(heartbeat_status_prompt());

    let output = run_juliet_exec_with_role_recovery(
        workspace,
        juliet,
        &record.role,
        &exec_args,
        &[exec_args.len() - 1],
        logger,
    )?;
    parse_juliet_exec_output(&output)
}

fn send_message_to_juliet(
    workspace: &Path,
    juliet: &ToolCommand,
    record: &RunRecord,
    message: &str,
    logger: &mut TimestampLogger,
) -> Result<JulietExecResult> {
    let mut exec_args = vec![
        "exec".to_string(),
        "--project".to_string(),
        record.role.clone(),
        "--json".to_string(),
    ];

    if let Some(resume_id) = &record.juliet_resume_id {
        exec_args.push("--continue".to_string());
        exec_args.push(resume_id.clone());
    }

    exec_args.push("codex".to_string());
    exec_args.push(message.to_string());

    let output = run_juliet_exec_with_role_recovery(
        workspace,
        juliet,
        &record.role,
        &exec_args,
        &[exec_args.len() - 1],
        logger,
    )?;
    parse_juliet_exec_output(&output)
}

fn run_juliet_exec_with_role_recovery(
    workspace: &Path,
    juliet: &ToolCommand,
    role: &str,
    exec_args: &[String],
    redacted_arg_indexes: &[usize],
    logger: &mut TimestampLogger,
) -> Result<CommandResult> {
    let output = run_and_log_command_with_redactions(
        workspace,
        juliet,
        exec_args,
        redacted_arg_indexes,
        true,
        true,
        logger,
    )?;
    if output.status_code == 0 {
        return Ok(output);
    }

    if !output_mentions_missing_role(&output, role) {
        return Ok(output);
    }

    logger.log(format!(
        "Juliet role '{}' is missing. Running auto-init and retrying command.",
        role
    ))?;

    match ensure_juliet_role_initialized_with_logging(workspace, juliet, role, logger)? {
        RoleInitOutcome::Initialized => logger.log(format!(
            "Juliet role '{}' initialized during heartbeat recovery.",
            role
        ))?,
        RoleInitOutcome::AlreadyExists => logger.log(format!(
            "Juliet role '{}' already existed during heartbeat recovery.",
            role
        ))?,
    }

    run_and_log_command_with_redactions(
        workspace,
        juliet,
        exec_args,
        redacted_arg_indexes,
        true,
        true,
        logger,
    )
}

fn ask_codex_for_decision(
    workspace: &Path,
    tools: &RuntimeTools,
    spec_text: &str,
    record: &RunRecord,
    juliet_status: &str,
    logger: &mut TimestampLogger,
) -> Result<CodexDecision> {
    let output_path = codex_output_file_path(workspace, &record.id);
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let prompt = build_codex_prompt(tools, spec_text, record, juliet_status);
    let args = vec![
        "exec".to_string(),
        "--output-last-message".to_string(),
        output_path.display().to_string(),
        prompt,
    ];

    let output = run_and_log_command_with_redactions(
        workspace,
        &tools.codex,
        &args,
        &[args.len() - 1],
        false,
        false,
        logger,
    )?;
    if output.status_code != 0 {
        bail!(
            "codex exec returned non-zero exit code {}",
            output.status_code
        );
    }

    let decision_text = fs::read_to_string(&output_path)
        .with_context(|| format!("failed to read {}", output_path.display()))?;
    logger.log(format!(
        "Codex raw decision ({} chars): {}",
        decision_text.len(),
        summarize_for_log(&decision_text, 320)
    ))?;

    parse_codex_decision(&decision_text)
}

fn parse_codex_decision(text: &str) -> Result<CodexDecision> {
    let mut intent = String::new();
    let mut action: Option<DecisionAction> = None;
    let mut message_lines = Vec::new();
    let mut reading_message = false;

    for line in text.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();

        if upper.starts_with("INTENT:") {
            intent = trimmed["INTENT:".len()..].trim().to_string();
            reading_message = false;
            continue;
        }

        if upper.starts_with("ACTION:") {
            let value = trimmed["ACTION:".len()..].trim().to_ascii_uppercase();
            action = if value.contains("NO_ACTION") {
                Some(DecisionAction::NoAction)
            } else if value.contains("RESPOND") {
                Some(DecisionAction::Respond)
            } else if value.contains("HALT") {
                Some(DecisionAction::Halt)
            } else {
                None
            };
            reading_message = false;
            continue;
        }

        if upper.starts_with("MESSAGE:") {
            let initial = trimmed["MESSAGE:".len()..].trim();
            if !initial.is_empty() {
                message_lines.push(initial.to_string());
            }
            reading_message = true;
            continue;
        }

        if reading_message {
            message_lines.push(line.to_string());
        }
    }

    let inferred_action = match action {
        Some(a) => a,
        None => {
            let up = text.to_ascii_uppercase();
            if up.contains("NO_ACTION") {
                DecisionAction::NoAction
            } else if up.contains("HALT") {
                DecisionAction::Halt
            } else {
                DecisionAction::Respond
            }
        }
    };

    if intent.is_empty() {
        intent = text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("No intent provided")
            .trim()
            .to_string();
    }

    let mut message = message_lines.join("\n").trim().to_string();
    if message.is_empty() {
        message = match inferred_action {
            DecisionAction::NoAction => "No action required this heartbeat.".to_string(),
            DecisionAction::Halt => {
                "Halting heartbeat and awaiting operator direction.".to_string()
            }
            DecisionAction::Respond => text.trim().to_string(),
        };
    }

    Ok(CodexDecision {
        intent,
        action: inferred_action,
        message,
    })
}

fn parse_juliet_exec_output(output: &CommandResult) -> Result<JulietExecResult> {
    if output.status_code != 0 {
        bail!(
            "juliet exec failed with code {}\nstdout:\n{}\nstderr:\n{}",
            output.status_code,
            output.stdout,
            output.stderr
        );
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(output.stdout.trim()) {
        return juliet_from_json_value(parsed);
    }

    for line in output.stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return juliet_from_json_value(parsed);
            }
        }
    }

    let combined = format!("{}\n{}", output.stdout, output.stderr);
    for line in combined.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return juliet_from_json_value(parsed);
            }
        }
    }

    Ok(JulietExecResult {
        text: output.stdout.trim().to_string(),
        resume_id: None,
    })
}

fn juliet_from_json_value(value: Value) -> Result<JulietExecResult> {
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let resume_id = value
        .get("resume_id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .filter(|value| !value.trim().is_empty());

    Ok(JulietExecResult { text, resume_id })
}

fn run_and_log_command(
    workspace: &Path,
    tool: &ToolCommand,
    args: &[String],
    logger: &mut TimestampLogger,
) -> Result<CommandResult> {
    run_and_log_command_with_redactions(workspace, tool, args, &[], true, true, logger)
}

fn run_and_log_command_with_redactions(
    workspace: &Path,
    tool: &ToolCommand,
    args: &[String],
    redacted_arg_indexes: &[usize],
    log_stdout: bool,
    log_stderr: bool,
    logger: &mut TimestampLogger,
) -> Result<CommandResult> {
    let mut logged_args: Vec<String> = args.to_vec();
    for &idx in redacted_arg_indexes {
        if let Some(arg) = logged_args.get_mut(idx) {
            *arg = "<redacted>".to_string();
        }
    }

    logger.log(format!(
        "Running command: {}",
        tool.render_command(&logged_args)
    ))?;
    let result = tool.run_capture(workspace, args)?;
    logger.log(format!("Command exit code: {}", result.status_code))?;

    if log_stdout && !result.stdout.is_empty() {
        logger.log("stdout begin")?;
        logger.log(&result.stdout)?;
        logger.log("stdout end")?;
    } else if !log_stdout && !result.stdout.is_empty() {
        logger.log("stdout omitted (sensitive payload redacted).")?;
    }

    if log_stderr && !result.stderr.is_empty() {
        logger.log("stderr begin")?;
        logger.log(&result.stderr)?;
        logger.log("stderr end")?;
    } else if !log_stderr && !result.stderr.is_empty() {
        logger.log("stderr omitted (sensitive payload redacted).")?;
    }

    Ok(result)
}

fn introspect_runtime_tools(
    workspace: &Path,
    logger: &mut TimestampLogger,
) -> Result<RuntimeTools> {
    let juliet = discover_juliet_tool(workspace)?;
    verify_juliet_help(&juliet.help_output)?;

    let juliet_exec_help_output =
        juliet.run_capture(workspace, &["exec".to_string(), "--help".to_string()])?;
    let juliet_exec_help = format!(
        "{}{}",
        juliet_exec_help_output.stdout, juliet_exec_help_output.stderr
    );
    verify_juliet_exec_help(&juliet_exec_help)?;

    let linter = discover_linter_tool(workspace)?;
    verify_linter_help(&linter.help_output)?;
    let linter_help = linter.help_output.clone();

    let codex = discover_codex_tool(workspace)?;
    verify_codex_help(&codex.help_output)?;

    logger.log("Introspection complete for juliet, julietscript-lint, and codex.")?;

    Ok(RuntimeTools {
        juliet,
        juliet_exec_help,
        linter,
        linter_help,
        codex,
    })
}

fn discover_juliet_tool(workspace: &Path) -> Result<ToolCommand> {
    let manifest = workspace.join("../juliet/Cargo.toml");
    let candidates = vec![
        vec!["juliet".to_string()],
        vec![
            "cargo".to_string(),
            "run".to_string(),
            "-q".to_string(),
            "--manifest-path".to_string(),
            manifest.display().to_string(),
            "--".to_string(),
        ],
    ];

    discover_tool("juliet", workspace, candidates, &["--help"], |help| {
        help.contains("Usage: juliet") && help.contains("exec")
    })
}

fn discover_linter_tool(workspace: &Path) -> Result<ToolCommand> {
    let manifest = workspace.join("../julietscript/Cargo.toml");
    let candidates = vec![
        vec!["julietscript-lint".to_string()],
        vec![
            "cargo".to_string(),
            "run".to_string(),
            "-q".to_string(),
            "-p".to_string(),
            "julietscript-lint".to_string(),
            "--manifest-path".to_string(),
            manifest.display().to_string(),
            "--".to_string(),
        ],
    ];

    discover_tool(
        "julietscript-lint",
        workspace,
        candidates,
        &["--help"],
        |help| help.contains("Usage: julietscript-lint") && help.contains("--glob"),
    )
}

fn discover_codex_tool(workspace: &Path) -> Result<ToolCommand> {
    let candidates = vec![vec!["codex".to_string()]];

    discover_tool("codex", workspace, candidates, &["--help"], |help| {
        help.contains("Codex CLI") && help.contains("exec")
    })
}

fn discover_tool<F>(
    name: &'static str,
    workspace: &Path,
    candidates: Vec<Vec<String>>,
    help_args: &[&str],
    validator: F,
) -> Result<ToolCommand>
where
    F: Fn(&str) -> bool,
{
    for base in candidates {
        if base.is_empty() {
            continue;
        }

        let mut cmd = Command::new(&base[0]);
        cmd.args(&base[1..]);
        for arg in help_args {
            cmd.arg(arg);
        }
        cmd.current_dir(workspace);

        match cmd.output() {
            Ok(output) => {
                if !output.status.success() {
                    continue;
                }
                let merged = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if validator(&merged) {
                    return Ok(ToolCommand {
                        name,
                        base,
                        help_output: merged,
                    });
                }
            }
            Err(_) => continue,
        }
    }

    bail!(
        "unable to discover a working {} command. Install it or ensure ../{} is available",
        name,
        if name == "julietscript-lint" {
            "julietscript"
        } else {
            name
        }
    )
}

fn juliet_init_args(role: &str) -> Vec<String> {
    vec![
        "init".to_string(),
        "--project".to_string(),
        role.to_string(),
    ]
}

fn classify_role_init_outcome(output: &CommandResult) -> RoleInitOutcome {
    let merged = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    if merged.contains("already exists") {
        RoleInitOutcome::AlreadyExists
    } else {
        RoleInitOutcome::Initialized
    }
}

fn ensure_juliet_role_initialized(
    workspace: &Path,
    juliet: &ToolCommand,
    role: &str,
) -> Result<RoleInitOutcome> {
    let args = juliet_init_args(role);
    let output = juliet.run_capture(workspace, &args)?;
    if output.status_code != 0 {
        bail!(
            "failed to initialize juliet role '{}': exit code {}\nstdout:\n{}\nstderr:\n{}",
            role,
            output.status_code,
            output.stdout,
            output.stderr
        );
    }
    Ok(classify_role_init_outcome(&output))
}

fn ensure_juliet_role_initialized_with_logging(
    workspace: &Path,
    juliet: &ToolCommand,
    role: &str,
    logger: &mut TimestampLogger,
) -> Result<RoleInitOutcome> {
    let args = juliet_init_args(role);
    let output = run_and_log_command(workspace, juliet, &args, logger)?;
    if output.status_code != 0 {
        bail!(
            "failed to initialize juliet role '{}': exit code {}\nstdout:\n{}\nstderr:\n{}",
            role,
            output.status_code,
            output.stdout,
            output.stderr
        );
    }
    Ok(classify_role_init_outcome(&output))
}

fn output_mentions_missing_role(output: &CommandResult, role: &str) -> bool {
    let combined = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    let role_pattern = format!("role not found: {}", role.to_ascii_lowercase());
    combined.contains(&role_pattern) || combined.contains("run: juliet init --project")
}

fn lint_julietscript(workspace: &Path, linter: &ToolCommand, script_path: &Path) -> Result<()> {
    let output = run_linter_command(workspace, linter, script_path)?;
    if output.status_code != 0 {
        bail!(
            "julietscript lint failed for {}\nstdout:\n{}\nstderr:\n{}",
            script_path.display(),
            output.stdout,
            output.stderr
        );
    }

    Ok(())
}

fn lint_julietscript_with_logging(
    workspace: &Path,
    linter: &ToolCommand,
    script_path: &Path,
    logger: &mut TimestampLogger,
) -> Result<()> {
    let args = linter_args_for_path(workspace, script_path)?;
    let output = run_and_log_command(workspace, linter, &args, logger)?;
    if output.status_code != 0 {
        bail!(
            "julietscript lint failed for {} (exit code {})",
            script_path.display(),
            output.status_code
        );
    }
    Ok(())
}

fn run_linter_command(
    workspace: &Path,
    linter: &ToolCommand,
    script_path: &Path,
) -> Result<CommandResult> {
    let args = linter_args_for_path(workspace, script_path)?;
    linter.run_capture(workspace, &args)
}

fn linter_args_for_path(workspace: &Path, script_path: &Path) -> Result<Vec<String>> {
    let script_canonical = fs::canonicalize(script_path).with_context(|| {
        format!(
            "failed to resolve script path for linting: {}",
            script_path.display()
        )
    })?;

    let relative_or_abs = match script_canonical.strip_prefix(workspace) {
        Ok(relative) => relative.to_string_lossy().to_string(),
        Err(_) => script_canonical.display().to_string(),
    };

    Ok(vec![
        "--root".to_string(),
        workspace.display().to_string(),
        "--glob".to_string(),
        relative_or_abs,
    ])
}

fn verify_juliet_help(help: &str) -> Result<()> {
    if !(help.contains("Usage: juliet") && help.contains("exec")) {
        bail!("juliet --help output missing expected content");
    }
    Ok(())
}

fn verify_juliet_exec_help(help: &str) -> Result<()> {
    if !(help.contains("Usage: juliet exec")
        && help.contains("--json")
        && help.contains("--continue"))
    {
        bail!("juliet exec --help output missing expected options");
    }
    Ok(())
}

fn verify_linter_help(help: &str) -> Result<()> {
    if !(help.contains("Usage: julietscript-lint") && help.contains("--glob")) {
        bail!("julietscript-lint --help output missing expected options");
    }
    Ok(())
}

fn verify_codex_help(help: &str) -> Result<()> {
    if !(help.contains("Codex CLI") && help.contains("exec")) {
        bail!("codex --help output missing expected content");
    }
    Ok(())
}

fn build_codex_prompt(
    tools: &RuntimeTools,
    spec_text: &str,
    record: &RunRecord,
    juliet_status: &str,
) -> String {
    format!(
        "You are Fritz's reasoning step for Juliet orchestration.\
\nUse this runtime-discovered command context (from --help output) as the authoritative interface:\
\n[juliet --help]\n{}\
\n[juliet exec --help]\n{}\
\n[julietscript-lint --help]\n{}\
\nTask:\
1) Compare Juliet's latest status/needs report against the JulietScript spec.\
2) Decide whether Fritz should reply to Juliet on this heartbeat.\
3) If replying, craft a plain-language message that explains intent and next action (not raw config dumping).\
4) Use ACTION=HALT only when JulietScript indicates work should pause for operator direction. Do not HALT for incidental runtime issues.\
\nJuliet role: {}\
Latest Juliet status report:\
\"\"\"\n{}\n\"\"\"\
\nJulietScript spec:\
\"\"\"\n{}\n\"\"\"\
\nReturn exactly:\
INTENT: <one sentence>\
ACTION: <NO_ACTION or RESPOND or HALT>\
MESSAGE:\
<If RESPOND, the exact operator message Fritz should send to Juliet. If NO_ACTION, explain why no message is needed. If HALT, provide why execution is pausing and exactly what direction the operator must provide.>",
        tools.juliet.help_output,
        tools.juliet_exec_help,
        tools.linter_help,
        record.role,
        juliet_status,
        spec_text
    )
}

fn heartbeat_status_prompt() -> String {
    "Fritz heartbeat check. Review your current role state and report:\
1) whether work is in progress\
2) explicit needs from operator (if any)\
3) blockers and recommended next step\
If you need nothing right now, include the exact token NO_NEEDS."
        .to_string()
}

fn ensure_fritz_layout(workspace: &Path) -> Result<()> {
    let fritz = fritz_dir(workspace);
    fs::create_dir_all(fritz.join("specs"))
        .with_context(|| format!("failed to create {}", fritz.join("specs").display()))?;
    fs::create_dir_all(fritz.join("runs"))
        .with_context(|| format!("failed to create {}", fritz.join("runs").display()))?;
    fs::create_dir_all(fritz.join("logs"))
        .with_context(|| format!("failed to create {}", fritz.join("logs").display()))?;
    fs::create_dir_all(fritz.join("tmp"))
        .with_context(|| format!("failed to create {}", fritz.join("tmp").display()))?;

    let gitignore_path = fritz.join(".gitignore");
    let desired = "# Fritz runtime artifacts\nlogs/\ntmp/\nruns/\n";

    if !gitignore_path.exists() {
        fs::write(&gitignore_path, desired)
            .with_context(|| format!("failed to write {}", gitignore_path.display()))?;
    } else {
        let existing = fs::read_to_string(&gitignore_path)
            .with_context(|| format!("failed to read {}", gitignore_path.display()))?;
        let mut merged = existing.clone();
        if !merged.ends_with('\n') {
            merged.push('\n');
        }
        if !merged.contains("logs/") {
            merged.push_str("logs/\n");
        }
        if !merged.contains("tmp/") {
            merged.push_str("tmp/\n");
        }
        if !merged.contains("runs/") {
            merged.push_str("runs/\n");
        }
        if merged != existing {
            fs::write(&gitignore_path, merged)
                .with_context(|| format!("failed to update {}", gitignore_path.display()))?;
        }
    }

    let specs_gitkeep = fritz.join("specs").join(".gitkeep");
    if !specs_gitkeep.exists() {
        fs::write(&specs_gitkeep, "")
            .with_context(|| format!("failed to write {}", specs_gitkeep.display()))?;
    }

    let needs_path = needs_from_operator_path(workspace);
    if !needs_path.exists() {
        fs::write(&needs_path, "")
            .with_context(|| format!("failed to write {}", needs_path.display()))?;
    }

    Ok(())
}

fn canonicalize_existing_paths(workspace: &Path, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let absolute = fs::canonicalize(path)
            .with_context(|| format!("source file not found: {}", path.display()))?;
        let relative = pathdiff::diff_paths(&absolute, workspace).unwrap_or(absolute.clone());
        out.push(relative);
    }
    Ok(out)
}

fn group_source_files(paths: &[PathBuf]) -> Result<Vec<ArtifactGroup>> {
    let phase_re = Regex::new(r"(?i)phase[\s_-]*(\d+)").context("failed to compile phase regex")?;
    let token_re = Regex::new(r"[A-Za-z]+|[0-9]+").context("failed to compile token regex")?;

    let stopwords: HashSet<&str> = [
        "instructions",
        "instruction",
        "prd",
        "prds",
        "spec",
        "specs",
        "requirement",
        "requirements",
        "source",
        "sources",
        "file",
        "files",
        "doc",
        "docs",
    ]
    .into_iter()
    .collect();

    let mut grouped: HashMap<String, ArtifactGroup> = HashMap::new();

    for (idx, path) in paths.iter().enumerate() {
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("artifact")
            .to_string();
        let stem_lower = stem.to_ascii_lowercase();

        let phase_number = phase_re
            .captures(&stem_lower)
            .and_then(|captures| captures.get(1))
            .and_then(|m| m.as_str().parse::<u32>().ok());

        let mut tokens = Vec::new();
        for m in token_re.find_iter(&stem_lower) {
            let token = m.as_str();
            if token.is_empty() {
                continue;
            }
            if stopwords.contains(token) {
                continue;
            }
            if token == "phase" {
                continue;
            }
            if phase_number.is_some_and(|phase| token.parse::<u32>().ok() == Some(phase)) {
                continue;
            }
            tokens.push(token.to_string());
        }

        let semantic_key = if tokens.is_empty() {
            "artifact".to_string()
        } else {
            tokens.join(" ")
        };

        let group_key = match phase_number {
            Some(n) => format!("phase:{n}"),
            None => format!("name:{semantic_key}"),
        };

        let entry = grouped.entry(group_key).or_insert_with(|| ArtifactGroup {
            phase_number,
            semantic_key: semantic_key.clone(),
            files: Vec::new(),
            first_index: idx,
        });

        if idx < entry.first_index {
            entry.first_index = idx;
        }

        if entry.semantic_key == "artifact" && semantic_key != "artifact" {
            entry.semantic_key = semantic_key;
        }

        entry.files.push(path.clone());
    }

    let mut groups: Vec<ArtifactGroup> = grouped.into_values().collect();
    groups.sort_by(|a, b| match (a.phase_number, b.phase_number) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.first_index.cmp(&b.first_index),
    });

    for group in &mut groups {
        group.files.sort();
    }

    Ok(groups)
}

fn load_julietscript_example(workspace: &Path, linter: &ToolCommand) -> Result<String> {
    let output = linter.run_capture(workspace, &["example".to_string()])?;
    if output.status_code != 0 {
        bail!(
            "julietscript-lint example failed with exit code {}\nstdout:\n{}\nstderr:\n{}",
            output.status_code,
            output.stdout,
            output.stderr
        );
    }

    let example = output.stdout.trim().to_string();
    if example.is_empty() {
        bail!("julietscript-lint example returned empty output");
    }

    Ok(example)
}

fn generate_julietscript_with_exec(
    workspace: &Path,
    codex: &ToolCommand,
    linter_example: &str,
    prompt: &str,
    operator_email: &str,
    files: &[PathBuf],
    groups: &[ArtifactGroup],
    output_path: &Path,
) -> Result<String> {
    let codex_output = fritz_dir(workspace)
        .join("tmp")
        .join(format!("init-generated-{}.txt", Uuid::new_v4()));
    if let Some(parent) = codex_output.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let generation_prompt = build_init_generation_prompt(
        linter_example,
        prompt,
        operator_email,
        files,
        groups,
        output_path,
    );
    let args = vec![
        "exec".to_string(),
        "--output-last-message".to_string(),
        codex_output.display().to_string(),
        generation_prompt,
    ];

    let output = codex.run_capture(workspace, &args)?;
    if output.status_code != 0 {
        bail!(
            "codex exec failed while generating julietscript (exit code {})\nstdout:\n{}\nstderr:\n{}",
            output.status_code,
            output.stdout,
            output.stderr
        );
    }

    let raw = fs::read_to_string(&codex_output)
        .with_context(|| format!("failed to read codex output {}", codex_output.display()))?;
    let mut cleaned = strip_markdown_code_fence(&raw).trim().to_string();
    if cleaned.is_empty() {
        bail!("codex exec returned empty julietscript output");
    }
    if !cleaned.ends_with('\n') {
        cleaned.push('\n');
    }

    Ok(cleaned)
}

fn build_init_generation_prompt(
    linter_example: &str,
    prompt: &str,
    operator_email: &str,
    files: &[PathBuf],
    groups: &[ArtifactGroup],
    output_path: &Path,
) -> String {
    let prompt_line = prompt
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let source_file_lines = files
        .iter()
        .map(|path| format!("- {}", path.display()))
        .collect::<Vec<_>>()
        .join("\n");

    let artifact_names = artifact_names_for_groups(groups);
    let group_lines = groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            let deps = if index == 0 {
                "none".to_string()
            } else {
                artifact_names[index - 1].clone()
            };
            let files = group
                .files
                .iter()
                .map(|path| format!("\"{}\"", escape_dsl_string(path)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "- {} (depends on: {}) from [{}]",
                artifact_names[index], deps, files
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let escaped_email = escape_dsl_text(operator_email);

    format!(
        "Generate a JulietScript file for `fritz init`.
Use the following `julietscript-lint example` output as authoritative syntax and structure guidance.

[julietscript-lint example]
{linter_example}
[/julietscript-lint example]

Inputs:
- Operator intent: {prompt_line}
- Operator email: {operator_email}
- Requested output path: {}
- Source files:
{source_file_lines}
- Suggested artifact chain:
{group_lines}

Hard requirements:
1) Return raw JulietScript only (no markdown fences, no explanation).
2) Include exactly one global runtime block:
juliet {{
  engine = codex;
}}
3) Include exactly this global value line:
set \"operator_email\" as \"{escaped_email}\";
4) Include reusable preflight/failure policies, one rubric, and one cadence.
5) Create one source-seeded artifact per suggested artifact chain entry using `julietArtifactSourceFiles`.
6) For every artifact after the first, include `using [<previous artifact>]`.
7) Each create statement should include `with {{ preflight, failureTriage, cadence, rubric }}` attachments.
8) Reflect the operator intent in preflight policy text.
9) Produce syntax that passes `julietscript-lint`.
",
        output_path.display()
    )
}

fn strip_markdown_code_fence(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_string();
    }

    let mut lines = trimmed.lines();
    let Some(first_line) = lines.next() else {
        return String::new();
    };

    if !first_line.trim_start().starts_with("```") {
        return trimmed.to_string();
    }

    let mut body = Vec::new();
    for line in lines {
        if line.trim_start().starts_with("```") {
            break;
        }
        body.push(line);
    }

    if body.is_empty() {
        trimmed.to_string()
    } else {
        body.join("\n").trim().to_string()
    }
}

fn enforce_operator_email_global(script_text: &str, operator_email: &str) -> String {
    let escaped_email = escape_dsl_text(operator_email);
    let set_line = format!("set \"operator_email\" as \"{}\";", escaped_email);

    let set_re =
        match Regex::new(r#"(?m)^\s*set\s+"operator_email"\s+as\s+"(?:\\.|[^"\\])*"\s*;\s*$"#) {
            Ok(re) => re,
            Err(_) => return script_text.to_string(),
        };

    if set_re.is_match(script_text) {
        return set_re
            .replace_all(script_text, set_line.as_str())
            .to_string();
    }

    let juliet_block_re = match Regex::new(r#"(?s)juliet\s*\{.*?\}"#) {
        Ok(re) => re,
        Err(_) => return format!("{set_line}\n\n{}", script_text.trim_start()),
    };

    if let Some(block) = juliet_block_re.find(script_text) {
        let before = &script_text[..block.end()];
        let after = script_text[block.end()..].trim_start();
        if after.is_empty() {
            format!("{before}\n\n{set_line}\n")
        } else {
            format!("{before}\n\n{set_line}\n\n{after}")
        }
    } else {
        let body = script_text.trim_start();
        if body.is_empty() {
            format!("{set_line}\n")
        } else {
            format!("{set_line}\n\n{body}")
        }
    }
}

fn artifact_names_for_groups(groups: &[ArtifactGroup]) -> Vec<String> {
    let mut names = Vec::with_capacity(groups.len());
    let mut used = HashSet::new();

    for (index, group) in groups.iter().enumerate() {
        let base = match group.phase_number {
            Some(phase) => {
                let theme = to_pascal_case(&group.semantic_key);
                if theme.is_empty() {
                    format!("Phase{}Artifact", phase)
                } else {
                    format!("Phase{}{}", phase, theme)
                }
            }
            None => {
                let theme = to_pascal_case(&group.semantic_key);
                if theme.is_empty() {
                    format!("Artifact{}", index + 1)
                } else {
                    theme
                }
            }
        };

        let mut candidate = base.clone();
        let mut suffix = 2;
        while used.contains(&candidate) {
            candidate = format!("{}{}", base, suffix);
            suffix += 1;
        }

        used.insert(candidate.clone());
        names.push(candidate);
    }

    names
}

fn to_pascal_case(input: &str) -> String {
    let token_re = match Regex::new(r"[A-Za-z0-9]+") {
        Ok(re) => re,
        Err(_) => return String::new(),
    };

    let mut output = String::new();
    for token_match in token_re.find_iter(input) {
        let token = token_match.as_str();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let mut chars = lower.chars();
        if let Some(first) = chars.next() {
            output.push(first.to_ascii_uppercase());
            output.extend(chars);
        }
    }

    output
}

fn default_script_output_path(workspace: &Path, prompt: &str) -> PathBuf {
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    let slug = slugify(prompt);
    fritz_dir(workspace)
        .join("specs")
        .join(format!("{}-{}.julietscript", timestamp, slug))
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }

    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "project".to_string()
    } else {
        trimmed.chars().take(36).collect()
    }
}

fn run_record_path(workspace: &Path, run_id: &str) -> PathBuf {
    fritz_dir(workspace)
        .join("runs")
        .join(format!("{}.json", run_id))
}

fn run_log_path(workspace: &Path, run_id: &str) -> PathBuf {
    fritz_dir(workspace)
        .join("logs")
        .join(format!("{}.log", run_id))
}

fn codex_output_file_path(workspace: &Path, run_id: &str) -> PathBuf {
    fritz_dir(workspace)
        .join("tmp")
        .join(format!("codex-last-{}.txt", run_id))
}

fn needs_from_operator_path(workspace: &Path) -> PathBuf {
    fritz_dir(workspace).join("needs_from_operator.md")
}

fn read_needs_from_operator(workspace: &Path) -> Result<String> {
    let path = needs_from_operator_path(workspace);
    if !path.exists() {
        return Ok(String::new());
    }
    fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))
}

fn write_needs_from_operator(workspace: &Path, content: &str) -> Result<()> {
    let path = needs_from_operator_path(workspace);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&path, content).with_context(|| format!("failed to write {}", path.display()))
}

fn clear_needs_from_operator(workspace: &Path) -> Result<()> {
    write_needs_from_operator(workspace, "")
}

fn clear_needs_if_no_paused_runs(workspace: &Path) -> Result<()> {
    let has_paused = load_run_records(workspace)?
        .iter()
        .any(|record| record.status == "paused_waiting_operator");
    if !has_paused {
        clear_needs_from_operator(workspace)?;
    }
    Ok(())
}

fn format_needs_request(record: &RunRecord, request: &str, halted_at: &str) -> String {
    format!(
        "# Pending Operator Direction\n\nrun_id: {}\nrole: {}\nhalted_at: {}\n\n{}\n",
        record.id,
        record.role,
        halted_at,
        request.trim()
    )
}

fn load_run_records(workspace: &Path) -> Result<Vec<RunRecord>> {
    let runs_dir = fritz_dir(workspace).join("runs");
    let mut records = Vec::new();

    if !runs_dir.exists() {
        return Ok(records);
    }

    for entry in
        fs::read_dir(&runs_dir).with_context(|| format!("failed to read {}", runs_dir.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", runs_dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }

        let content = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let record = serde_json::from_str::<RunRecord>(&content)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        records.push(record);
    }

    Ok(records)
}

fn read_run_record(path: &Path) -> Result<RunRecord> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read run record {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("failed to parse run record {}", path.display()))
}

fn write_run_record(path: &Path, record: &RunRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let tmp_path = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(record).context("failed to serialize run record")?;
    fs::write(&tmp_path, content)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to move {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;

    Ok(())
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    match Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "-._/=+".contains(ch))
    {
        return value.to_string();
    }

    format!("'{}'", value.replace('\'', "'\\''"))
}

fn make_absolute_in_workspace(workspace: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

fn fritz_dir(workspace: &Path) -> PathBuf {
    workspace.join(".fritz")
}

fn escape_dsl_string(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn escape_dsl_text(value: &str) -> String {
    value.to_string().replace('\\', "\\\\").replace('"', "\\\"")
}

fn summarize_for_log(text: &str, max_chars: usize) -> String {
    let collapsed = text.replace('\n', " ").replace('\r', " ");
    let trimmed = collapsed.trim();
    if trimmed.len() <= max_chars {
        trimmed.to_string()
    } else {
        format!("{}...", &trimmed[..max_chars])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_codex_decision_respond() {
        let text = "INTENT: Unblock phase execution\nACTION: RESPOND\nMESSAGE:\nPlease run phase 2 after confirming branch alignment.";
        let decision = parse_codex_decision(text).expect("decision should parse");
        assert_eq!(decision.intent, "Unblock phase execution");
        assert!(matches!(decision.action, DecisionAction::Respond));
        assert!(
            decision
                .message
                .contains("Please run phase 2 after confirming branch alignment")
        );
    }

    #[test]
    fn parse_codex_decision_no_action() {
        let text =
            "INTENT: Wait for completion\nACTION: NO_ACTION\nMESSAGE:\nNo response required.";
        let decision = parse_codex_decision(text).expect("decision should parse");
        assert!(matches!(decision.action, DecisionAction::NoAction));
        assert_eq!(decision.message, "No response required.");
    }

    #[test]
    fn parse_codex_decision_halt() {
        let text = "INTENT: Await manual checkpoint\nACTION: HALT\nMESSAGE:\nPause here. Operator must provide next branch target and retry policy.";
        let decision = parse_codex_decision(text).expect("decision should parse");
        assert!(matches!(decision.action, DecisionAction::Halt));
        assert!(
            decision
                .message
                .contains("Operator must provide next branch target")
        );
    }

    #[test]
    fn groups_phase_files_together() {
        let paths = vec![
            PathBuf::from("/tmp/01-phase1-webgl-instructions.md"),
            PathBuf::from("/tmp/phase-1-webgl-prd.md"),
            PathBuf::from("/tmp/02-phase2-depth-instructions.md"),
            PathBuf::from("/tmp/phase-2-depth-prd.md"),
        ];

        let groups = group_source_files(&paths).expect("grouping should work");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].phase_number, Some(1));
        assert_eq!(groups[1].phase_number, Some(2));
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[1].files.len(), 2);
    }

    #[test]
    fn strips_markdown_code_fence_when_present() {
        let fenced = "```julietscript\njuliet {\n  engine = codex;\n}\n```\n";
        let stripped = strip_markdown_code_fence(fenced);
        assert_eq!(stripped, "juliet {\n  engine = codex;\n}");
    }

    #[test]
    fn enforces_operator_email_global_by_inserting_after_juliet_block() {
        let script = "juliet {\n  engine = codex;\n}\n\npolicy Preflight = \"\"\"check\"\"\";\n";
        let updated = enforce_operator_email_global(script, "operator@example.com");
        assert!(updated.contains("set \"operator_email\" as \"operator@example.com\";"));
        assert!(
            updated.find("set \"operator_email\"").expect("global line")
                > updated.find("juliet {").expect("juliet block")
        );
    }

    #[test]
    fn enforces_operator_email_global_by_replacing_existing_value() {
        let script =
            "juliet {\n  engine = codex;\n}\n\nset \"operator_email\" as \"old@example.com\";\n";
        let updated = enforce_operator_email_global(script, "new@example.com");
        assert!(updated.contains("set \"operator_email\" as \"new@example.com\";"));
        assert!(!updated.contains("old@example.com"));
    }
}
