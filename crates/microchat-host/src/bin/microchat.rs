use microchat_api::format_bits;
use microchat_host::{
    ConsentStatus, DeleteOutcome, FsEvent, Manager, ManagerConfig, ManagerError, PluginFileView,
    SourceStatus,
};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn print_event(event: &FsEvent) {
    match event {
        FsEvent::Added { path, hash } => {
            println!("detected plugin {} (hash {})", path.display(), hash);
        }
        FsEvent::Changed {
            path,
            old_hash,
            new_hash,
        } => println!(
            "plugin {} changed ({} -> {})",
            path.display(),
            old_hash,
            new_hash
        ),
        FsEvent::Removed { path } => {
            println!("plugin file removed: {}", path.display());
        }
    }
}

fn usage() {
    println!(
        "microchat - native AI harness host\n\
         \n\
         USAGE:\n\
         \x20 microchat [--plugins-dir DIR] [--data-dir DIR]\n\
         \n\
         ENVIRONMENT:\n\
         \x20 MICROCHAT_PLUGINS_DIR   default ./plugins\n\
         \x20 MICROCHAT_DATA_DIR      default ./microchat-data\n\
         \n\
         The host kernel owns only the plugin consent/manager menu and routing.\n\
         Chat and other user features are plugins."
    );
}

fn prompt(reader: &mut impl BufRead, label: &str) -> io::Result<Option<String>> {
    print!("{label}");
    io::stdout().flush()?;
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()))
}

fn print_status(manager: &Manager) {
    println!("\n--- Plugin files ---");
    let files = manager.plugin_files();
    if files.is_empty() {
        println!("(none)");
    }
    for (idx, file) in files.iter().enumerate() {
        print_file(idx + 1, file);
    }
    let invalid = manager.invalid_files();
    if !invalid.is_empty() {
        println!("--- Invalid plugin files ---");
        for bad in invalid {
            println!("  {}: {}", bad.path.display(), bad.error);
        }
    }
    let active = manager.active_plugins();
    if !active.is_empty() {
        println!("--- Running plugins ---");
        for act in active {
            let source = match act.source {
                SourceStatus::Present => "source present",
                SourceStatus::Missing => "SOURCE FILE MISSING",
                SourceStatus::Replaced => "source file replaced by another version",
            };
            println!(
                "  {} {} hash={} path={} [{}]",
                act.identity,
                act.version,
                act.hash,
                act.path.display(),
                source
            );
        }
    }
}

fn print_file(idx: usize, file: &PluginFileView) {
    let decision = match file.decision {
        ConsentStatus::Pending => "needs consent",
        ConsentStatus::Approved => "approved",
        ConsentStatus::Denied => "denied",
    };
    let mut flags = Vec::new();
    if file.identity_disabled {
        flags.push("disabled");
    }
    if file.active {
        flags.push("active");
    }
    let flag_str = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(", "))
    };
    println!(
        "  {idx}) {} {} - {}{}\n     path: {}\n     hash: {}\n     provides: {}\n     requests: {}\n     state: {}",
        file.identity,
        file.version,
        file.description,
        flag_str,
        file.path.display(),
        file.hash,
        format_bits(file.provided, false),
        format_bits(file.requested, true),
        decision,
    );
    if let Some(err) = &file.load_error {
        println!("     load error: {err}");
    }
}

fn manage_plugins(manager: &Manager, reader: &mut impl BufRead) -> io::Result<()> {
    loop {
        print_status(manager);
        let Some(input) = prompt(
            reader,
            "\nSelect plugin number to act on, 'r' to rescan, or 'q' to go back: ",
        )?
        else {
            return Ok(());
        };
        match input.trim() {
            "" | "q" | "Q" => return Ok(()),
            "r" | "R" => match manager.scan() {
                Ok(events) => println!("scan complete: {} filesystem event(s)", events.len()),
                Err(e) => println!("scan failed: {e}"),
            },
            other => {
                let Ok(idx) = other.parse::<usize>() else {
                    println!("invalid selection");
                    continue;
                };
                let files = manager.plugin_files();
                let Some(file) = files.get(idx.saturating_sub(1)) else {
                    println!("no plugin at that number");
                    continue;
                };
                let file = file.clone();
                let action_prompt = format!(
                    "Action for {} {}: [a]ccept, [d]eny, [e]nable, [x]disable, [y]disable+delete, [b]ack: ",
                    file.identity, file.version
                );
                let Some(action) = prompt(reader, &action_prompt)? else {
                    return Ok(());
                };
                let result: Result<Option<DeleteOutcome>, ManagerError> = match action.trim() {
                    "a" | "A" => manager.accept_hash(&file.hash).map(|_| None),
                    "d" | "D" => manager.deny_hash(&file.hash).map(|_| None),
                    "e" | "E" => manager.enable_identity(&file.identity).map(|_| None),
                    "x" | "X" => manager.disable_identity(&file.identity).map(|_| None),
                    "y" | "Y" => manager
                        .disable_and_delete(&file.identity)
                        .map(Some),
                    "b" | "B" | "" => continue,
                    _ => {
                        println!("unknown action");
                        continue;
                    }
                };
                match result {
                    Ok(Some(outcome)) => match outcome {
                        DeleteOutcome::Deleted(path) => {
                            println!("deleted {}", path.display());
                        }
                        DeleteOutcome::AlreadyMissing(path) => {
                            println!("source already missing: {}", path.display());
                        }
                        DeleteOutcome::SkippedReplaced {
                            path,
                            expected_hash,
                            found_hash,
                        } => println!(
                            "did not delete {}: file now contains hash {} (disabled version was {})",
                            path.display(),
                            found_hash,
                            expected_hash
                        ),
                        DeleteOutcome::DeleteFailed { path, error } => {
                            println!(
                                "plugin disabled and unloaded, but deleting {} failed: {error}",
                                path.display()
                            );
                        }
                        DeleteOutcome::NoSource => {
                            println!("plugin disabled; no source file found to delete");
                        }
                    },
                    Ok(None) => {
                        println!("action completed");
                    }
                    Err(e) => println!("action failed: {e}"),
                }
                let _ = manager.scan();
            }
        }
    }
}

fn chat(manager: &Manager, reader: &mut impl BufRead) -> io::Result<()> {
    println!("Chat mode (type '/quit' to return to the menu)");
    let session_id = manager.create_session("cli chat");
    loop {
        let Some(line) = prompt(reader, "chat> ")? else {
            return Ok(());
        };
        if line == "/quit" || line == "/exit" {
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        let results = match manager.send_session_message(session_id, &line) {
            Ok(results) => results,
            Err(e) => {
                println!("chat failed: {e}");
                continue;
            }
        };
        if results.is_empty() {
            println!("(no enabled chat plugin)");
            continue;
        }
        for result in results {
            match result.result {
                Ok(bytes) => println!(
                    "{} {}: {}",
                    result.plugin,
                    result.version,
                    String::from_utf8_lossy(&bytes)
                ),
                Err(e) => println!("{} {}: error: {e}", result.plugin, result.version),
            }
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut plugins_dir = std::env::var("MICROCHAT_PLUGINS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("plugins"));
    let mut data_dir = std::env::var("MICROCHAT_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("microchat-data"));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--plugins-dir" => {
                let Some(v) = args.next() else {
                    eprintln!("--plugins-dir requires a value");
                    std::process::exit(2);
                };
                plugins_dir = PathBuf::from(v);
            }
            "--data-dir" => {
                let Some(v) = args.next() else {
                    eprintln!("--data-dir requires a value");
                    std::process::exit(2);
                };
                data_dir = PathBuf::from(v);
            }
            "--help" | "-h" => {
                usage();
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                usage();
                std::process::exit(2);
            }
        }
    }
    let config = ManagerConfig::new(plugins_dir, data_dir).with_stable_interval(Duration::from_millis(60));
    let manager = match Manager::new(config) {
        Ok(m) => Arc::new(m),
        Err(e) => {
            eprintln!("failed to start host: {e}");
            std::process::exit(1);
        }
    };
    match manager.scan() {
        Ok(events) => {
            for event in &events {
                print_event(event);
            }
        }
        Err(e) => eprintln!("initial scan failed: {e}"),
    }
    let _watcher = match manager.watch(Duration::from_millis(500), |event| print_event(&event)) {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            eprintln!("failed to start plugin watcher: {e}");
            None
        }
    };
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    loop {
        println!("\nMicrochat");
        println!("  1) Plugin manager and consent menu");
        println!("  2) Chat");
        println!("  3) Rescan plugins");
        println!("  4) Show host logs");
        println!("  0) Quit");
        let choice = match prompt(&mut reader, "> ") {
            Ok(Some(c)) => c,
            _ => break,
        };
        match choice.trim() {
            "1" => {
                let _ = manage_plugins(&manager, &mut reader);
            }
            "2" => {
                let _ = chat(&manager, &mut reader);
            }
            "3" => match manager.scan() {
                Ok(events) => println!("scan complete: {} event(s)", events.len()),
                Err(e) => println!("scan failed: {e}"),
            },
            "4" => {
                let logs = manager.logs();
                if logs.is_empty() {
                    println!("(no host logs)");
                }
                for log in logs {
                    println!("[{}] level {}: {}", log.plugin, log.level, log.message);
                }
            }
            "0" | "q" | "Q" => break,
            _ => println!("invalid choice"),
        }
    }
}
