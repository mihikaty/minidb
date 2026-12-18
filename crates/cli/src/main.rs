//! A tiny REPL for poking at the storage engine. Data is saved to disk, so
//! quitting and reopening keeps everything.
//!
//! ```text
//! $ cargo run -p minidb-cli              # uses ./data
//! $ cargo run -p minidb-cli -- /tmp/db   # or any directory
//! > put name mihika
//! OK
//! > get name
//! mihika
//! ```

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use minidb_storage::{Db, Result};

fn main() -> ExitCode {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "data".to_string());
    let mut db = match Db::open(&dir) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("could not open database at {dir}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    let recovery = db.recovery();
    // Counting keys reads every table, so it's left to the `len` command.
    println!(
        "minidb at {dir} (replayed {} log records)",
        recovery.records
    );
    if recovery.truncated_bytes > 0 {
        println!(
            "note: cut {} bytes of an incomplete write off the log (left by a crash)",
            recovery.truncated_bytes
        );
    }
    println!("commands: put <k> <v> | get <k> | del <k> | scan <start> <end> | len | exit");
    loop {
        print!("> ");
        stdout.flush().ok();

        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break; // EOF (Ctrl-D)
        }
        let parts: Vec<&str> = line.split_whitespace().collect();

        // Each command returns a Result; errors are printed and the REPL
        // keeps going, the way a database shell should.
        let result = match parts.as_slice() {
            [] => continue,
            ["exit"] | ["quit"] => break,
            ["put", k, v] => db.put(k.as_bytes(), v.as_bytes()).map(|()| println!("OK")),
            ["get", k] => db.get(k.as_bytes()).map(|v| match v {
                Some(v) => println!("{}", String::from_utf8_lossy(&v)),
                None => println!("(nil)"),
            }),
            ["del", k] => db.delete(k.as_bytes()).map(|()| println!("OK")),
            ["scan", start, end] => print_scan(&db, start, end),
            ["len"] => db.len().map(|n| println!("{n}")),
            _ => {
                println!("unknown command");
                Ok(())
            }
        };

        if let Err(e) = result {
            println!("error: {e}");
        }
    }
    ExitCode::SUCCESS
}

fn print_scan(db: &Db, start: &str, end: &str) -> Result<()> {
    let mut rows = 0;
    for entry in db.scan(start.as_bytes(), end.as_bytes())? {
        let (k, v) = entry?;
        println!(
            "{} = {}",
            String::from_utf8_lossy(&k),
            String::from_utf8_lossy(&v)
        );
        rows += 1;
    }
    println!("({rows} rows)");
    Ok(())
}
