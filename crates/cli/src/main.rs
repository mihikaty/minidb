//! A tiny REPL for poking at the storage engine.
//!
//! ```text
//! $ cargo run -p minidb-cli
//! > put name mihika
//! OK
//! > get name
//! mihika
//! ```

use std::io::{self, BufRead, Write};

use minidb_storage::Db;

fn main() {
    let mut db = Db::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    println!(
        "minidb — commands: put <k> <v> | get <k> | del <k> | scan <start> <end> | len | exit"
    );
    loop {
        print!("> ");
        stdout.flush().ok();

        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break; // EOF (Ctrl-D)
        }
        let parts: Vec<&str> = line.split_whitespace().collect();

        match parts.as_slice() {
            [] => continue,
            ["exit"] | ["quit"] => break,
            ["put", k, v] => {
                db.put(k.as_bytes(), v.as_bytes());
                println!("OK");
            }
            ["get", k] => match db.get(k.as_bytes()) {
                Some(v) => println!("{}", String::from_utf8_lossy(&v)),
                None => println!("(nil)"),
            },
            ["del", k] => {
                db.delete(k.as_bytes());
                println!("OK");
            }
            ["scan", start, end] => {
                let rows = db.scan(start.as_bytes(), end.as_bytes());
                for (k, v) in &rows {
                    println!(
                        "{} = {}",
                        String::from_utf8_lossy(k),
                        String::from_utf8_lossy(v)
                    );
                }
                println!("({} rows)", rows.len());
            }
            ["len"] => println!("{}", db.len()),
            _ => println!("unknown command"),
        }
    }
}
