//! `trueup` command-line interface.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use trueup_connect::Connection;
use trueup_core::{FloatMode, Precision, Profile, TableName};
use trueup_engine::{ApplyOptions, DiffOptions, Strategy, apply, diff};
use trueup_plan::Plan;
use trueup_sql::{Dialect, render_script};

#[derive(Parser, Debug)]
#[command(
    name = "trueup",
    version,
    about = "Diff two databases, even across engines, and close the gap with a guarded, reversible plan.",
    after_help = "Exit codes: 0 identical / success, 1 differences found, 2 error.\n\
                  Connection strings: postgres://user:pass@host/db, sqlite://path/to/file.db, \
                  mysql://user:pass@host/db, mariadb://user:pass@host/db"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Compare SOURCE with TARGET and optionally write a plan that makes
    /// TARGET equal to SOURCE.
    Diff(Box<DiffArgs>),
    /// Inspect or transform a plan file.
    #[command(subcommand)]
    Plan(PlanCommand),
    /// Apply a plan to its target in one transaction.
    Apply(ApplyArgs),
}

#[derive(clap::Args, Debug)]
struct DiffArgs {
    /// Source connection string (the state you want).
    #[arg(env = "TRUEUP_SOURCE", hide_env_values = true)]
    source: String,
    /// Target connection string (the state you have).
    #[arg(env = "TRUEUP_TARGET", hide_env_values = true)]
    target: String,
    /// Compare only these tables (repeatable): `orders` or `sales.orders`.
    #[arg(short, long = "table")]
    tables: Vec<String>,
    /// Key for a table without a primary key: `table=col1,col2` (repeatable).
    #[arg(long = "key")]
    keys: Vec<String>,
    /// Schemas to read (repeatable). Defaults to PostgreSQL user schemas or the MySQL/MariaDB URL database.
    #[arg(long = "schema")]
    schemas: Vec<String>,
    /// Comparison profile.
    #[arg(long, default_value = "cross-engine")]
    profile: String,
    /// Override timestamp precision.
    #[arg(long, value_enum)]
    timestamp_precision: Option<PrecisionArg>,
    /// Compare floats to this many significant digits (0 = bit-exact).
    #[arg(long)]
    float_digits: Option<u8>,
    /// Treat empty strings as NULL (Oracle semantics).
    #[arg(long)]
    empty_string_null: bool,
    /// Compare non-key text case-insensitively.
    #[arg(long)]
    ignore_case: bool,
    /// Output format.
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Example rows per category in the report.
    #[arg(long, default_value_t = 5)]
    sample: usize,
    /// Write a synchronisation plan to this file.
    #[arg(long)]
    plan: Option<PathBuf>,
    /// Stop collecting plan rows after this many changes.
    #[arg(long, default_value_t = 1_000_000)]
    max_plan_changes: usize,
    /// Plan rows that swap unique values by parking one row of each swap on
    /// a temporary value (NULL where allowed, else an unused value of the
    /// column's type) inside the apply's transaction. Without it, swaps are
    /// reported and the plan is refused.
    #[arg(long, requires = "plan")]
    park_unique_swaps: bool,
    /// auto: fingerprint key ranges inside each database and stream only the
    /// ranges that differ, where every column allows it; stream: move every
    /// row; bisect: like auto, but say why a table had to stream.
    #[arg(long, value_enum, default_value_t = StrategyArg::Auto)]
    strategy: StrategyArg,
    /// Bisect: stream a differing range once it has at most this many rows.
    #[arg(long, default_value_t = 10_000)]
    segment_rows: u64,
    /// Parallel connections per side: tables are spread over them, and a
    /// single bisected table's segments (PostgreSQL shares one snapshot
    /// across them; other engines use 1).
    #[arg(short, long, default_value_t = 4)]
    jobs: usize,
    /// Write the report here instead of stdout.
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Do not look for column values that concentrate the differences
    /// (saves one GROUP BY per candidate column on differing tables).
    #[arg(long)]
    no_attribution: bool,
    /// Also write the JSON report here (any --format).
    #[arg(long)]
    report_json: Option<PathBuf>,
    /// Pass only if the differences are exactly changes in these columns,
    /// in every row: `users.email,users.phone,*.ssn` (repeatable). For
    /// verifying masked or anonymised copies. Rows added or removed, any
    /// other changed column, or an expected column that changed in no row
    /// fail the run.
    #[arg(long = "expect-changed-columns", value_name = "TABLE.COLUMN,...")]
    expect_changed_columns: Vec<String>,
    /// Wait this long after the comparison, then read every differing row
    /// again on both sides (`30s`, `2m`, `500ms`). Rows that now agree were
    /// in flight, e.g. replication lag on a live replica, and do not count.
    /// Cannot be combined with --plan.
    #[arg(long, value_parser = parse_duration, conflicts_with = "plan")]
    recheck: Option<std::time::Duration>,
    /// With --recheck: most differing rows per table read again.
    #[arg(long, default_value_t = 100_000, requires = "recheck")]
    recheck_max: usize,
    /// With --expect-changed-columns: also fail when an expected column
    /// changed in less than this share of rows (0-1), e.g. 0.99.
    #[arg(long, requires = "expect_changed_columns")]
    min_changed_share: Option<f64>,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum StrategyArg {
    Auto,
    Stream,
    Bisect,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum Format {
    Text,
    Json,
    Markdown,
    /// A self-contained page: no scripts, no external assets.
    Html,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum PrecisionArg {
    Nanos,
    Micros,
    Millis,
    Seconds,
}

#[derive(Subcommand, Debug)]
enum PlanCommand {
    /// Summarise a plan, or print the exact SQL it will run.
    Show {
        file: PathBuf,
        /// Print the SQL script instead of the summary.
        #[arg(long)]
        sql: bool,
        /// Show the inverse plan (what undoes this one).
        #[arg(long)]
        inverse: bool,
    },
    /// Write the inverse of a plan: applying it after the original restores
    /// the target.
    Inverse {
        file: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
}

#[derive(clap::Args, Debug)]
struct ApplyArgs {
    /// Plan file written by `trueup diff --plan`.
    plan: PathBuf,
    /// Target connection string (must match the plan's target).
    #[arg(env = "TRUEUP_TARGET", hide_env_values = true)]
    target: String,
    /// Print the SQL without executing it.
    #[arg(long)]
    dry_run: bool,
    /// Apply even if the connection differs from the plan's recorded target.
    #[arg(long)]
    force: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Diff(args) => run_diff(*args).await,
        Command::Plan(PlanCommand::Show { file, sql, inverse }) => {
            let mut plan = read_plan(&file)?;
            if inverse {
                plan = plan.inverse();
            }
            if sql {
                print!("{}", render_script(&plan, dialect_of(&plan)?));
            } else {
                print!("{}", summarise(&plan));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Plan(PlanCommand::Inverse { file, output }) => {
            let plan = read_plan(&file)?.inverse();
            std::fs::write(&output, plan.to_json()).with_context(|| format!("writing {}", output.display()))?;
            eprintln!("inverse plan written to {} ({})", output.display(), plan.stats());
            Ok(ExitCode::SUCCESS)
        }
        Command::Apply(args) => {
            let plan = read_plan(&args.plan)?;
            if args.dry_run {
                print!("{}", render_script(&plan, dialect_of(&plan)?));
                return Ok(ExitCode::SUCCESS);
            }
            let mut target = Connection::open(&args.target).await?;
            let report = apply(&plan, &mut target, ApplyOptions { force: args.force }).await?;
            eprintln!("applied {} statement(s), {} row(s); committed", report.statements, report.rows);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn profile_from(args: &DiffArgs) -> Result<Profile> {
    let Some(mut p) = Profile::by_name(&args.profile) else {
        bail!("unknown profile {:?} (expected strict or cross-engine)", args.profile);
    };
    let mut customised = false;
    if let Some(tp) = args.timestamp_precision {
        p.timestamp_precision = match tp {
            PrecisionArg::Nanos => Precision::Nanos,
            PrecisionArg::Micros => Precision::Micros,
            PrecisionArg::Millis => Precision::Millis,
            PrecisionArg::Seconds => Precision::Seconds,
        };
        customised = true;
    }
    if let Some(d) = args.float_digits {
        p.float = if d == 0 { FloatMode::Exact } else { FloatMode::Significant(d.min(17)) };
        customised = true;
    }
    if args.empty_string_null {
        p.empty_string_is_null = true;
        customised = true;
    }
    if args.ignore_case {
        p.case_insensitive_text = true;
        customised = true;
    }
    if customised {
        p.name.push('*');
    }
    Ok(p)
}

fn parse_keys(specs: &[String]) -> Result<HashMap<TableName, Vec<String>>> {
    let mut keys = HashMap::new();
    for spec in specs {
        let Some((table, cols)) = spec.split_once('=') else {
            bail!("--key expects table=col1,col2, got {spec:?}");
        };
        let cols: Vec<String> = cols.split(',').map(|c| c.trim().to_owned()).filter(|c| !c.is_empty()).collect();
        if cols.is_empty() {
            bail!("--key {spec:?} names no columns");
        }
        keys.insert(TableName::parse(table), cols);
    }
    Ok(keys)
}

fn parse_duration(text: &str) -> Result<std::time::Duration, String> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().map_err(|_| format!("{text:?} is not a duration such as 30s, 2m or 500ms"))?;
    let seconds = match unit {
        "ms" => value / 1000.0,
        "s" | "" => value,
        "m" => value * 60.0,
        _ => return Err(format!("{text:?}: use ms, s or m")),
    };
    if !(0.0..=3600.0).contains(&seconds) {
        return Err(format!("{text:?}: between 0 and 60m"));
    }
    Ok(std::time::Duration::from_secs_f64(seconds))
}

async fn run_diff(args: DiffArgs) -> Result<ExitCode> {
    let expectation = if args.expect_changed_columns.is_empty() {
        None
    } else {
        Some(
            trueup_engine::expect::Expectation::parse(&args.expect_changed_columns, args.min_changed_share)
                .map_err(|e| anyhow::anyhow!("--expect-changed-columns: {e}"))?,
        )
    };
    let opts = DiffOptions {
        profile: profile_from(&args)?,
        tables: args.tables.iter().map(|t| TableName::parse(t)).collect(),
        keys: parse_keys(&args.keys)?,
        schemas: args.schemas.clone(),
        sample: args.sample,
        plan: args.plan.is_some(),
        max_plan_changes: args.max_plan_changes,
        strategy: match args.strategy {
            StrategyArg::Auto => Strategy::Auto,
            StrategyArg::Stream => Strategy::Stream,
            StrategyArg::Bisect => Strategy::Bisect,
        },
        segment_rows: args.segment_rows,
        jobs: args.jobs.max(1),
        attribution: !args.no_attribution,
        recheck: args.recheck,
        recheck_max: args.recheck_max,
        park_unique_swaps: args.park_unique_swaps,
        ..DiffOptions::default()
    };
    let mut source = Connection::open(&args.source).await.context("opening source")?;
    let mut target = Connection::open(&args.target).await.context("opening target")?;
    let mut outcome = diff(&mut source, &mut target, &opts).await?;
    if let Some(e) = &expectation {
        outcome.report.apply_expectation(e);
    }
    let rendered = match args.format {
        Format::Text => outcome.report.to_text(),
        Format::Json => outcome.report.to_json() + "\n",
        Format::Markdown => outcome.report.to_markdown(),
        Format::Html => outcome.report.to_html(),
    };
    match &args.output {
        Some(path) => std::fs::write(path, rendered).with_context(|| format!("writing {}", path.display()))?,
        None => print!("{rendered}"),
    }
    if let Some(path) = &args.report_json {
        std::fs::write(path, outcome.report.to_json() + "\n").with_context(|| format!("writing {}", path.display()))?;
    }
    if let (Some(path), Some(plan)) = (&args.plan, &outcome.plan) {
        std::fs::write(path, plan.to_json()).with_context(|| format!("writing {}", path.display()))?;
        eprintln!(
            "plan written to {} ({}); review with `trueup plan show --sql {}`",
            path.display(),
            plan.stats(),
            path.display()
        );
    }
    Ok(if outcome.report.passes() { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

fn read_plan(path: &PathBuf) -> Result<Plan> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Plan::from_json(&text)?)
}

fn dialect_of(plan: &Plan) -> Result<Dialect> {
    Dialect::from_engine(&plan.target.engine).with_context(|| format!("no SQL dialect for {}", plan.target.engine))
}

fn summarise(plan: &Plan) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "plan     {}", plan.hash);
    let _ = writeln!(s, "created  {}", plan.created_at);
    let _ = writeln!(s, "source   {} ({})", plan.source.display, plan.source.engine);
    let _ = writeln!(s, "target   {} ({})", plan.target.display, plan.target.engine);
    let _ = writeln!(s, "profile  {}", plan.profile.name);
    let _ = writeln!(s, "total    {}", plan.stats());
    if plan.requires_deferred_constraints {
        let _ = writeln!(s, "note     foreign keys are checked at commit (cycle in the data)");
    }
    if plan.parked > 0 {
        let _ =
            writeln!(s, "note     {} unique swap(s) parked on a temporary value (one extra update each)", plan.parked);
    }
    let _ = writeln!(s, "\nexecution order:");
    for (i, step) in plan.steps.iter().enumerate() {
        let tp = &plan.tables[step.table];
        let n = step.rows.len();
        let _ = writeln!(
            s,
            "  {:>2}. {:<6} {:>8} row(s)  {}",
            i + 1,
            format!("{:?}", step.kind).to_lowercase(),
            n,
            tp.table
        );
    }
    s
}
