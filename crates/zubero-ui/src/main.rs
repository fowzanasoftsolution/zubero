use std::env;
use zubero_gpu_proto::{ControlRequest, GpuCommand};
use zubero_ui::client::{send_control, send_gpu};
use zubero_ui::{FrameStats, SensorState};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut control_addr: Option<String> = None;
    let mut gpu_addr: Option<String> = None;
    let mut open_window = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--control" => {
                if let Some(a) = args.get(i + 1) {
                    control_addr = Some(a.clone());
                    i += 1;
                }
            }
            "--gpu" => {
                if let Some(a) = args.get(i + 1) {
                    gpu_addr = Some(a.clone());
                    i += 1;
                }
            }
            "--window" => open_window = true,
            _ => {}
        }
        i += 1;
    }

    if let Some(ref addr) = control_addr {
        match send_control(addr, &ControlRequest::GetStatus) {
            Ok(resp) => println!("vmm status: {resp:?}"),
            Err(e) => {
                eprintln!("failed to query vmm at {addr}: {e}");
                std::process::exit(1);
            }
        }
    }
    if let Some(ref addr) = gpu_addr {
        match send_gpu(addr, &GpuCommand::Ping) {
            Ok(resp) => println!("gpu-worker ping: {resp:?}"),
            Err(e) => {
                eprintln!("failed to ping gpu-worker at {addr}: {e}");
                std::process::exit(1);
            }
        }
    }

    if open_window {
        #[cfg(all(feature = "gui", target_os = "windows"))]
        {
            let Some(g_addr) = gpu_addr.as_deref() else {
                eprintln!("--window requires --gpu <host:port>");
                std::process::exit(2);
            };
            if let Err(e) = zubero_ui::win32_window::run_window(
                "Zubero Android Emulator",
                g_addr,
                control_addr.as_deref(),
                540,
                960,
            ) {
                eprintln!("window error: {e}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(all(feature = "gui", target_os = "windows")))]
        {
            eprintln!("rebuild with `--features gui` on Windows to open a native window");
            std::process::exit(2);
        }
    }

    let stats = FrameStats::new(120);
    let sensors = SensorState::default();
    println!(
        "zubero-ui shell ready (headless build; battery={}%, avg_fps={:.1})",
        sensors.battery_percent,
        stats.average_fps()
    );
}
