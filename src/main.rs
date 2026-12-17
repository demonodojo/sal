use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use clap::{Parser, Subcommand};
use sal_compiler::target::{Target, Toolchain};
use sal_compiler::ast::Program;
use sal_compiler::compile::{compile_file, compile_program, CompileOptions};
use sal_compiler::diag::Diagnostic;
use sal_compiler::fuse::fuse_module;
use sal_compiler::infer::infer_program;
use sal_compiler::ir::lower_program;
use sal_compiler::llvm::{host_tensors_for_module, emit_llvm_with_tensors, LlvmOptions};
use sal_compiler::parser::parse;
use sal_compiler::typed::TypedProgram;

#[derive(Parser)]
#[command(name = "sal", version, about = "Bootstrap compiler for sal")]
struct Cli {
    #[arg(long, global = true, value_enum)]
    target: Option<Target>,
    #[arg(short = 'o', long, global = true)]
    output: Option<PathBuf>,
    /// Build and link with ASan + UBSan (leaks, double free, use-after-free).
    #[arg(long, global = true)]
    sanitize: bool,
    /// Owner-controlled policy for experimental restricted compilation.
    #[arg(long, global = true, requires = "security_lock")]
    security_policy: Option<PathBuf>,
    /// Reviewed security lock; required together with --security-policy.
    #[arg(long, global = true, requires = "security_policy")]
    security_lock: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Experimental source capability audit; does not compile or sandbox code.
    Capabilities {
        #[command(subcommand)]
        command: CapabilityCommands,
    },
    Check {
        file: PathBuf,
        #[arg(long, default_value = "cpu")]
        device: String,
        #[arg(long, default_value = "human")]
        error_format: String,
    },
    Build {
        file: PathBuf,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        instrument: bool,
        #[arg(long, default_value = "cpu")]
        device: String,
        #[arg(long)]
        instrument_out: Option<PathBuf>,
        #[arg(long, default_value = "human")]
        error_format: String,
    },
    Run {
        file: PathBuf,
        #[arg(last = true)]
        args: Vec<String>,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        instrument: bool,
        #[arg(long, default_value = "cpu")]
        device: String,
        #[arg(long)]
        instrument_out: Option<PathBuf>,
        #[arg(long, default_value = "human")]
        error_format: String,
    },
    Fmt {
        file: PathBuf,
    },
    Emit {
        kind: String,
        file: PathBuf,
    },
    /// Compare the bootstrap IR of a file with the IR of a selfhost binary.
    /// Prints the first differing line; exits 1 when they differ.
    Parity {
        file: PathBuf,
        /// Selfhost binary (default: target/sal-out/selfhost-stage2, from `sal selfhost`).
        #[arg(long)]
        selfhost: Option<PathBuf>,
    },
    /// Bootstrap selfhost, then recompile it with that binary (stage2).
    Selfhost {
        #[arg(long)]
        release: bool,
        #[arg(long)]
        instrument: bool,
        /// Stage2 binary path (default: target/sal-out/selfhost-stage2).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Download git dependencies into the global cache and write Sal.lock.
    Fetch {
        #[arg(long)]
        update: bool,
    },
    /// Fetch dependencies and link each one under `sal_modules/<name>`.
    Install {
        #[arg(long)]
        update: bool,
    },
    /// Add a git dependency to Sal.toml and run fetch.
    Add {
        name: String,
        #[arg(long)]
        git: String,
        #[arg(long, default_value = "0.1")]
        version: String,
    },
    /// Run `test_*.sal` under a directory (default `tests/sal`).
    Test {
        #[arg(default_value = "tests/sal")]
        dir: PathBuf,
        #[arg(long)]
        release: bool,
    },
    /// Compile from a JSON AST (`sal emit ast` output).
    Compile {
        /// Path to a JSON-serialized `Program`.
        #[arg(long)]
        ast: PathBuf,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        instrument: bool,
        #[arg(long, default_value = "cpu")]
        device: String,
        #[arg(long, default_value = "human")]
        error_format: String,
    },
}

#[derive(Subcommand)]
enum CapabilityCommands {
    /// Generate a candidate lock from the restricted compiler graph.
    SnapshotRestricted {
        file: PathBuf,
        #[arg(long)]
        policy: PathBuf,
    },
    /// Audit the actual transformed compiler graph without emitting code.
    AuditTransformed {
        file: PathBuf,
        #[arg(long)]
        policy: PathBuf,
    },
    /// Audit declarations, known source operations and owner grants.
    Audit {
        file: PathBuf,
        /// Explicit owner-controlled policy file.
        #[arg(long)]
        policy: PathBuf,
    },
    /// Print a candidate lock to stdout for explicit owner review.
    Snapshot {
        file: PathBuf,
        #[arg(long)]
        policy: PathBuf,
    },
    /// Compare a reviewed lock with the current source and policy.
    VerifyLock {
        file: PathBuf,
        #[arg(long)]
        policy: PathBuf,
        #[arg(long)]
        lock: PathBuf,
    },
    /// List declared capabilities after checking the source import graph.
    List {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{}", info);
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!("stack backtrace:\n{}", bt);
    }));
    let cli = Cli::parse();
    if cli.sanitize {
        std::env::set_var("SAL_SANITIZE", "1");
    }
    let toolchain = Toolchain::new(cli.target.unwrap_or_else(Target::host));
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // These commands can export unchecked AST/IR or invoke a different
    // compiler. Until they carry reviewed provenance, deny them in opted-in
    // projects rather than silently falling back to legacy compilation.
    let unreviewed_source = match &cli.command {
        Commands::Emit { file, .. } | Commands::Parity { file, .. } => Some(file.as_path()),
        Commands::Compile { ast, .. } => Some(ast.as_path()),
        Commands::Test { dir, .. } => Some(dir.as_path()),
        Commands::Selfhost { .. } => Some(root.as_path()),
        _ => None,
    };
    if let Some(source) = unreviewed_source {
        match sal_compiler::security_policy::discover_project(&root, Some(source)) {
            Ok(None) => {}
            Ok(Some(_)) => {
                eprintln!("security project requires reviewed source compilation; this command is not yet supported");
                std::process::exit(1);
            }
            Err(e) => { eprintln!("{e}"); std::process::exit(1); }
        }
    }
    let security = match (&cli.security_policy, &cli.security_lock) {
        (Some(policy), Some(lock)) => {
            if !matches!(&cli.command, Commands::Check { .. } | Commands::Build { .. } | Commands::Run { .. }) {
                eprintln!("restricted compilation supports check, build and run only");
                std::process::exit(1);
            }
            let read = |p: &PathBuf| std::fs::read_to_string(p).unwrap_or_else(|e| {
                eprintln!("{}: {e}", p.display()); std::process::exit(1);
            });
            let policy = read(policy);
            let lock = sal_compiler::security_lock::SecurityLock::parse(&read(lock)).unwrap_or_else(|e| {
                eprintln!("{e}"); std::process::exit(1);
            });
            eprintln!("experimental restricted compilation; not a runtime sandbox");
            Some((policy, lock))
        }
        (None, None) => None,
        _ => { eprintln!("both security policy and reviewed lock are required"); std::process::exit(1); }
    };
    match cli.command {
        Commands::Capabilities { command } => {
            if let CapabilityCommands::SnapshotRestricted { file, policy } = &command {
                let source = std::fs::read_to_string(policy).unwrap_or_else(|e| {
                    eprintln!("{}: {e}", policy.display());
                    std::process::exit(1);
                });
                let review_root = match sal_compiler::security_policy::discover_project(&root, Some(file)) {
                    Ok(Some(project)) => project,
                    Ok(None) => root.clone(),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                };
                match sal_compiler::modules::restricted_graph_snapshot(file, &review_root, &source) {
                    Ok(lock) => println!("{}", serde_json::to_string_pretty(&lock).expect("json")),
                    Err(diags) => { print_diags(&diags, "human"); std::process::exit(1); }
                }
                return;
            }
            if let CapabilityCommands::AuditTransformed { file, policy } = &command {
                eprintln!("experimental transformed graph audit; not a compiler security guarantee");
                let source = std::fs::read_to_string(policy).unwrap_or_else(|e| {
                    eprintln!("{}: {e}", policy.display());
                    std::process::exit(1);
                });
                if let Err(diags) = sal_compiler::modules::audit_transformed_graph(file, &root, &source) {
                    print_diags(&diags, "human");
                    std::process::exit(1);
                }
                println!("experimental transformed graph audit passed");
                return;
            }
            eprintln!("experimental source audit only; not a compiler security guarantee");
            let (file, policy, json, snapshot, lock) = match command {
                CapabilityCommands::AuditTransformed { .. } | CapabilityCommands::SnapshotRestricted { .. } => unreachable!("handled above"),
                CapabilityCommands::Audit { file, policy } => (file, Some(policy), false, false, None),
                CapabilityCommands::List { file, json } => (file, None, json, false, None),
                CapabilityCommands::Snapshot { file, policy } => (file, Some(policy), false, true, None),
                CapabilityCommands::VerifyLock { file, policy, lock } => (file, Some(policy), false, false, Some(lock)),
            };
            let (graph, hashes) = match sal_compiler::security_audit::audited_snapshot(&file, &root) {
                Ok(graph) => graph,
                Err(diags) => {
                    print_diags(&diags, "human");
                    std::process::exit(1);
                }
            };
            if let Some(policy) = policy {
                let result = (|| -> Result<(), String> {
                    let source = std::fs::read_to_string(&policy)
                        .map_err(|e| format!("{}: {e}", policy.display()))?;
                    sal_compiler::security_policy::check_policy(&source, &file, &root, &graph)?;
                    if snapshot || lock.is_some() {
                        use sal_compiler::security_lock::SecurityLock;
                        let current = SecurityLock::from_snapshot(&graph, &hashes, &source)?;
                        if let Some(path) = lock {
                            let old = std::fs::read_to_string(&path)
                                .map_err(|e| format!("{}: {e}", path.display()))?;
                            SecurityLock::parse(&old)?.verify(&current)?;
                            println!("experimental security lock matches");
                        } else {
                            println!("{}", serde_json::to_string_pretty(&current).map_err(|e| e.to_string())?);
                        }
                    } else {
                        println!("experimental source and policy audit passed");
                    }
                    Ok(())
                })();
                if let Err(message) = result {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
            } else if json {
                let rows = graph.iter().map(|(name, module)| serde_json::json!({
                    "module": name,
                    "declared": module.declared.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
                    "imports": &module.imports,
                })).collect::<Vec<_>>();
                println!("{}", serde_json::to_string_pretty(&rows).expect("json"));
            } else {
                for (name, module) in graph {
                    let caps = module.declared.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ");
                    println!("{name}: {}", if caps.is_empty() { "none" } else { &caps });
                }
            }
        }
        Commands::Check {
            file,
            device,
            error_format,
        } => {
            if let Err(diags) = compile_with_security(&file, &configured_opts(&root, false, false, &device, true, &toolchain, None), security.as_ref()).map(|_| ()) {
                print_diags(&diags, &error_format);
                std::process::exit(1);
            }
        }
        Commands::Build {
            file,
            release,
            instrument,
            device,
            instrument_out: _,
            error_format,
        } => match build_configured(&file, &root, release, instrument, &device, &toolchain, cli.output.clone(), security.as_ref()) {
            Ok(path) => println!("{}", path.display()),
            Err(diags) => {
                print_diags(&diags, &error_format);
                std::process::exit(1);
            }
        },
        Commands::Run {
            file,
            args,
            release,
            instrument,
            device,
            instrument_out,
            error_format,
        } => {
            if toolchain.target != Target::host() {
                eprintln!("sal run: el destino no se puede ejecutar en este sistema; usa sal build");
                std::process::exit(1);
            }
            let bin = match build_configured(&file, &root, release, instrument, &device, &toolchain, cli.output.clone(), security.as_ref()) {
                Ok(p) => p,
                Err(diags) => {
                    print_diags(&diags, &error_format);
                    std::process::exit(1);
                }
            };
            let mut cmd = Command::new(std::fs::canonicalize(&bin).unwrap_or(bin));
            cmd.args(args);
            if instrument {
                cmd.env("SAL_INSTRUMENT", "1");
            }
            let output = cmd.output().unwrap_or_else(|e| {
                eprintln!("sal run: {e}");
                std::process::exit(1);
            });
            let _ = std::io::stdout().write_all(&output.stdout);
            let _ = std::io::stderr().write_all(&output.stderr);
            // `--instrument-out` captures the process stderr (JSON event lines).
            if let Some(out) = instrument_out {
                if let Err(e) = std::fs::write(&out, &output.stderr) {
                    eprintln!("failed to write --instrument-out: {e}");
                }
            }
            if !output.status.success() {
                std::process::exit(output.status.code().unwrap_or(1));
            }
        }
        Commands::Fmt { file } => {
            let src = std::fs::read_to_string(&file).expect("read");
            match sal_compiler::security_requirements::split_for_formatting(&src) {
                Ok(Some((header, body))) => {
                    let prog = parse(body).unwrap_or_else(|d| {
                        print_diags(&[d], "human");
                        std::process::exit(1);
                    });
                    print!("{header}{}", sal_compiler::fmt::format_program_with_comments(&prog, body));
                }
                Ok(None) => {
                    let prog = parse(&src).expect("parse");
                    print!("{}", sal_compiler::fmt::format_program_with_comments(&prog, &src));
                }
                Err(d) => {
                    print_diags(&[d], "human");
                    std::process::exit(1);
                }
            }
        }
        Commands::Emit { kind, file } => {
            if kind == "ir" {
                match sal_compiler::compile::bootstrap_ir_text(&file, &root, toolchain.target) {
                    Ok(text) => print!("{text}"),
                    Err(diags) => {
                        print_diags(&diags, "human");
                        std::process::exit(1);
                    }
                }
                return;
            }
            let src = std::fs::read_to_string(&file).expect("read");
            let mut prog = parse(&src).expect("parse");
            sal_compiler::interp::expand_interpolation(&mut prog);
            if let Err(diags) = sal_compiler::inline_for::unroll_inline_for(&mut prog) {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
            if let Err(diags) = sal_compiler::for_loops::desugar_for(&mut prog) {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
            if let Err(diags) = sal_compiler::loops::desugar_break(&mut prog) {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
            if let Err(diags) = sal_compiler::threads::desugar_thread_spawn(&mut prog) {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
            sal_compiler::protocols::desugar_drop_calls(&mut prog);
            if let Err(diags) = sal_compiler::methods::prepare_program(&mut prog) {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
            match kind.as_str() {
                "ast" => println!("{}", serde_json::to_string_pretty(&prog).expect("json")),
                "typed" => {
                    let infer = infer_program(&prog).expect("infer");
                    let typed = TypedProgram::from_program(prog, infer.expr_types_by_fn);
                    println!("{}", serde_json::to_string_pretty(&typed).expect("json"));
                }
                "llvm" => {
                    let mut ir = lower_program(&prog);
                    fuse_module(&mut ir);
                    let tensors = host_tensors_for_module(&ir, &prog);
                    print!(
                        "{}",
                        emit_llvm_with_tensors(
                            &ir,
                            &LlvmOptions {
                target: toolchain.target,
                                instrument: false,
                                extern_user_fns: HashMap::new(),
                                emit_entry_main: true,
                                struct_defs: sal_compiler::layout::collect_struct_defs(&prog),
                                agg_structs: sal_compiler::layout::collect_layout_structs(&prog),
                                fn_sigs: sal_compiler::scalarize::sigs_for_programs(
                                    &[&prog],
                                    &sal_compiler::layout::collect_layout_structs(&prog),
                                ),
                                program_symbols: sal_compiler::symbols::program_symbols(&[&prog])
                                    .into_iter()
                                    .collect(),
                            },
                            &tensors
                        )
                    );
                }
                other => {
                    eprintln!("unknown emit kind: {other}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Parity { file, selfhost } => {
            let bin = selfhost.unwrap_or_else(|| root.join("target/sal-out/selfhost-stage2"));
            match parity_report(&file, &root, toolchain.target, &bin) {
                Ok(None) => println!("parity ok: {}", file.display()),
                Ok(Some(report)) => {
                    print!("{report}");
                    std::process::exit(1);
                }
                Err(msg) => {
                    eprintln!("sal parity: {msg}");
                    std::process::exit(2);
                }
            }
        }
        Commands::Selfhost {
            release,
            instrument,
            out,
        } => match if toolchain.target == Target::Soso {
            eprintln!("sal selfhost: el compilador escrito en Sal todavía no está soportado en soso");
            std::process::exit(1);
        } else { build_selfhost_stage2(&root, release, instrument, out.as_ref()) } {
            Ok(path) => println!("{}", path.display()),
            Err(diags) => {
                print_diags(&diags, "human");
                std::process::exit(1);
            }
        },
        Commands::Fetch { update } => {
            if let Err(e) = sal_compiler::packages::fetch_packages(&root, update) {
                eprintln!("sal fetch: {e}");
                std::process::exit(1);
            }
        }
        Commands::Install { update } => {
            match sal_compiler::packages::install_packages(&root, update) {
                Ok(list) => {
                    for (name, target) in list {
                        println!("sal_modules/{name} -> {}", target.display());
                    }
                }
                Err(e) => {
                    eprintln!("sal install: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Add {
            name,
            git,
            version,
        } => {
            if let Err(e) =
                sal_compiler::packages::add_git_dependency(&root, &name, &git, &version)
            {
                eprintln!("sal add: {e}");
                std::process::exit(1);
            }
        }
        Commands::Test { dir, release } => {
            if let Err(code) = run_sal_tests(&root, &dir, release, &toolchain) {
                std::process::exit(code);
            }
        }
        Commands::Compile {
            ast,
            release,
            instrument,
            device,
            error_format,
        } => {
            let raw = std::fs::read_to_string(&ast).expect("read ast json");
            let prog: Program = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("failed to deserialize Program JSON: {e}");
                    std::process::exit(1);
                }
            };
            match compile_program(
                &prog,
                &configured_opts(&root, release, instrument, &device, false, &toolchain, cli.output.clone()),
            ) {
                Ok(art) => {
                    if let Some(bin) = art.binary {
                        println!("{}", bin.display());
                    }
                }
                Err(diags) => {
                    print_diags(&diags, &error_format);
                    std::process::exit(1);
                }
            }
        }
    }
}

fn run_sal_tests(root: &PathBuf, dir: &PathBuf, release: bool, toolchain: &Toolchain) -> Result<(), i32> {
    let test_dir = if dir.is_absolute() {
        dir.clone()
    } else {
        root.join(dir)
    };
    if !test_dir.is_dir() {
        eprintln!("sal test: not a directory: {}", test_dir.display());
        return Err(1);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&test_dir)
        .map_err(|e| {
            eprintln!("sal test: {e}");
            1
        })?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "sal")
                && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("test_"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        eprintln!("sal test: no test_*.sal in {}", test_dir.display());
        return Err(1);
    }
    let out_dir = root.join("target").join("sal-out").join("test");
    std::fs::create_dir_all(&out_dir).map_err(|_| 1)?;
    let mut failed = 0i32;
    for file in &files {
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("test");
        let bin = out_dir.join(stem);
        match compile_file(
            file,
            &configured_opts(root, release, false, "cpu", false, toolchain, Some(bin.clone())),
        ) {
            Ok(art) => {
                let bin = art.binary.unwrap_or(bin);
                let out = Command::new(bin).output().map_err(|e| {
                    eprintln!("sal test: run {}: {e}", file.display());
                    1
                })?;
                if !out.status.success() {
                    failed += 1;
                    eprintln!(
                        "sal test: FAIL {} (exit {:?})",
                        file.display(),
                        out.status.code()
                    );
                    let _ = std::io::stderr().write_all(&out.stderr);
                } else {
                    println!("sal test: ok {}", file.display());
                }
            }
            Err(diags) => {
                failed += 1;
                eprintln!("sal test: compile FAIL {}", file.display());
                print_diags(&diags, "human");
            }
        }
    }
    if failed > 0 {
        Err(failed.min(255) as i32)
    } else {
        Ok(())
    }
}

fn print_diags(diags: &[Diagnostic], error_format: &str) {
    if error_format == "json" {
        for d in diags {
            eprintln!("{}", serde_json::to_string(d).expect("diag json"));
        }
    } else {
        for d in diags {
            eprintln!("{}", d.format_human());
        }
    }
}

fn opts(
    root: &PathBuf,
    release: bool,
    instrument: bool,
    device: &str,
    skip_link: bool,
) -> CompileOptions {
    CompileOptions {
        toolchain: Default::default(),
        output: None,
        release,
        instrument,
        device: device.to_string(),
        project_root: root.clone(),
        skip_link,
    }
}


/// `None` when the bootstrap IR and the selfhost IR of `file` are identical;
/// otherwise a report naming the first differing line of each.
fn parity_report(
    file: &PathBuf,
    root: &PathBuf,
    target: Target,
    selfhost: &PathBuf,
) -> Result<Option<String>, String> {
    if !selfhost.exists() {
        return Err(format!(
            "no existe {} (ejecuta `sal selfhost` o pasa --selfhost <bin>)",
            selfhost.display()
        ));
    }
    let boot = sal_compiler::compile::bootstrap_ir_text(file, root, target).map_err(|diags| {
        diags
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let out = Command::new(selfhost)
        .arg(file)
        .current_dir(root)
        .output()
        .map_err(|e| format!("ejecutar {}: {e}", selfhost.display()))?;
    if !out.status.success() {
        return Err(format!(
            "el selfhost falló en {}: {}",
            file.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let self_ir = String::from_utf8_lossy(&out.stdout).into_owned();
    if boot == self_ir {
        return Ok(None);
    }
    let mut boot_lines = boot.lines();
    let mut self_lines = self_ir.lines();
    let mut line_no = 0usize;
    loop {
        line_no += 1;
        match (boot_lines.next(), self_lines.next()) {
            (Some(a), Some(b)) if a == b => continue,
            (None, None) => {
                return Ok(Some(format!(
                    "parity FAIL: {} difiere solo en los saltos de línea o el final\n",
                    file.display()
                )));
            }
            (a, b) => {
                return Ok(Some(format!(
                    "parity FAIL: {} difiere en la línea {line_no}\n  arranque: {}\n  selfhost: {}\n",
                    file.display(),
                    a.unwrap_or("<fin>"),
                    b.unwrap_or("<fin>")
                )));
            }
        }
    }
}

fn build_selfhost_stage2(
    root: &PathBuf,
    release: bool,
    instrument: bool,
    out: Option<&PathBuf>,
) -> Result<PathBuf, Vec<Diagnostic>> {
    let main = root.join("selfhost/main.sal");
    let stage1 = build(&main, root, release, instrument, "cpu", false)?;
    let stage2 = out.cloned().unwrap_or_else(|| {
        root.join("target")
            .join("sal-out")
            .join("selfhost-stage2")
    });
    if let Some(parent) = stage2.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            vec![Diagnostic::new(
                sal_compiler::diag::ErrorCode::EInternal,
                format!("create stage2 dir: {e}"),
                Default::default(),
            )]
        })?;
    }
    let output = Command::new(&stage1)
        .arg("selfhost/main.sal")
        .arg("-o")
        .arg(&stage2)
        .current_dir(root)
        .output()
        .map_err(|e| {
            vec![Diagnostic::new(
                sal_compiler::diag::ErrorCode::EInternal,
                format!("run stage1: {e}"),
                Default::default(),
            )]
        })?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr);
        return Err(vec![Diagnostic::new(
            sal_compiler::diag::ErrorCode::EInternal,
            format!("stage1 failed to build stage2: {msg}"),
            Default::default(),
        )]);
    }
    Ok(stage2)
}

fn build(
    file: &PathBuf,
    root: &PathBuf,
    release: bool,
    instrument: bool,
    device: &str,
    skip_link: bool,
) -> Result<PathBuf, Vec<Diagnostic>> {
    let art = compile_file(file, &opts(root, release, instrument, device, skip_link))?;
    art.binary.ok_or_else(|| {
        vec![Diagnostic::new(
            sal_compiler::diag::ErrorCode::EInternal,
            "no binary produced",
            Default::default(),
        )]
    })
}

fn configured_opts(root: &PathBuf, release: bool, instrument: bool, device: &str,
    skip_link: bool, toolchain: &Toolchain, output: Option<PathBuf>) -> CompileOptions {
    let mut o = opts(root, release, instrument, device, skip_link);
    o.toolchain = toolchain.clone();
    o.output = output;
    o
}

fn build_configured(file: &PathBuf, root: &PathBuf, release: bool, instrument: bool,
    device: &str, toolchain: &Toolchain, output: Option<PathBuf>,
    security: Option<&(String, sal_compiler::security_lock::SecurityLock)>) -> Result<PathBuf, Vec<Diagnostic>> {
    compile_with_security(file, &configured_opts(root, release, instrument, device, false, toolchain, output), security)?
        .binary.ok_or_else(|| vec![Diagnostic::new(sal_compiler::diag::ErrorCode::EInternal,
            "no binary produced", Default::default())])
}

fn compile_with_security(file: &std::path::Path, opts: &CompileOptions,
    security: Option<&(String, sal_compiler::security_lock::SecurityLock)>)
    -> Result<sal_compiler::compile::CompileArtifacts, Vec<Diagnostic>>
{
    match security {
        Some((policy, lock)) => sal_compiler::compile::compile_restricted_file(file, opts, policy, lock),
        None => compile_file(file, opts),
    }
}
