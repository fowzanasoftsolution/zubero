use std::env;
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::Duration;
use zubero_gpu_proto::{read_frame, write_frame, GpuCommand, GpuResponse};
use zubero_vmm::{VmConfig, VmInstance};

fn send_gpu_cmd(addr: &str, cmd: &GpuCommand) -> Result<GpuResponse, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &cmd.encode()).map_err(|e| e.to_string())?;
    let raw = read_frame(&mut stream).map_err(|e| e.to_string())?;
    GpuResponse::decode(&raw).map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut control_addr: Option<String> = None;
    let mut gpu_worker_bin: Option<String> = None;
    let mut gpu_listen: String = "127.0.0.1:17700".into();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--control" => {
                if let Some(a) = args.get(i + 1) {
                    control_addr = Some(a.clone());
                    i += 1;
                }
            }
            "--spawn-gpu-worker" => {
                if let Some(p) = args.get(i + 1) {
                    gpu_worker_bin = Some(p.clone());
                    i += 1;
                }
            }
            "--gpu-listen" => {
                if let Some(a) = args.get(i + 1) {
                    gpu_listen = a.clone();
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let mut vm = VmInstance::new(VmConfig::default()).unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(1);
    });

    let mut child_gpu = gpu_worker_bin.map(|bin| {
        let child = Command::new(&bin)
            .args(["--listen", &gpu_listen])
            .spawn()
            .unwrap_or_else(|e| {
                eprintln!("failed to spawn gpu-worker {bin}: {e}");
                std::process::exit(1);
            });
        // Wait briefly for worker socket to come up and verify with Ping.
        let mut ready = false;
        for _ in 0..20 {
            if matches!(
                send_gpu_cmd(&gpu_listen, &GpuCommand::Ping),
                Ok(GpuResponse::Pong)
            ) {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if ready {
            println!("connected to zubero-gpu-worker at {gpu_listen}");
        } else {
            eprintln!("warning: zubero-gpu-worker did not respond to Ping at {gpu_listen}");
        }
        child
    });

    if let Some(addr) = control_addr {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
            eprintln!("failed to bind control socket {addr}: {e}");
            std::process::exit(1);
        });
        println!(
            "zubero-vmm serving control IPC on {} (backend={})",
            listener.local_addr().unwrap(),
            vm.backend
        );
        if let Err(e) = vm.serve_control_loop(&listener) {
            eprintln!("control loop error: {e}");
        }
    } else {
        println!(
            "zubero-vmm initialized (backend={}, ram={} MiB, dirty_pages={})",
            vm.backend,
            vm.mem.total_bytes() / (1024 * 1024),
            vm.mem.total_dirty_pages()
        );
    }

    if let Some(mut child) = child_gpu.take() {
        let _ = send_gpu_cmd(&gpu_listen, &GpuCommand::Shutdown);
        let _ = child.wait();
    }
}
