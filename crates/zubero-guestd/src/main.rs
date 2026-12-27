use std::env;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use zubero_guestd::{GuestCommand, GuestState, GUESTD_VSOCK_PORT};

fn parse_cmd(line: &str) -> Option<GuestCommand> {
    match line.trim() {
        "STATUS" | "status" => Some(GuestCommand::Status),
        "BLANK" | "blank" => Some(GuestCommand::BlankDisplay),
        "SUSPEND" | "suspend" => Some(GuestCommand::PrepareSuspend),
        "RESUME" | "resume" => Some(GuestCommand::ResumeComplete),
        "SHUTDOWN" | "shutdown" => Some(GuestCommand::Shutdown),
        _ => None,
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut listen_addr: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--listen" {
            if let Some(a) = args.get(i + 1) {
                listen_addr = Some(a.clone());
                i += 1;
            }
        }
        i += 1;
    }

    let mut state = GuestState::default();
    if let Some(addr) = listen_addr {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
            eprintln!("zubero-guestd failed to bind {addr}: {e}");
            std::process::exit(1);
        });
        println!(
            "zubero-guestd listening on {} (vsock port {GUESTD_VSOCK_PORT})",
            listener.local_addr().unwrap()
        );
        for stream in listener.incoming().flatten() {
            let mut writer = match stream.try_clone() {
                Ok(w) => w,
                Err(_) => continue,
            };
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                if let Some(cmd) = parse_cmd(&line) {
                    let reply = state.handle(cmd);
                    let _ = writeln!(writer, "{reply}");
                    let _ = writer.flush();
                    if cmd == GuestCommand::Shutdown {
                        break;
                    }
                } else {
                    let _ = writeln!(writer, "ERR unknown_command");
                    let _ = writer.flush();
                }
            }
        }
        return;
    }

    println!(
        "zubero-guestd initialized (vsock port {GUESTD_VSOCK_PORT}, status={})",
        state.handle(GuestCommand::Status)
    );
}
