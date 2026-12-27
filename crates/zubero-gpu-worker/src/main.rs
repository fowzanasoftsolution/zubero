use std::env;
use std::net::TcpListener;
use zubero_gpu_worker::{preferred_display_handle, GpuBackend, GpuWorkerServer, SandboxPolicy};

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

    if let Some(addr) = listen_addr {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
            eprintln!("zubero-gpu-worker failed to bind {addr}: {e}");
            std::process::exit(1);
        });
        let mut server = GpuWorkerServer::new(GpuBackend::Software2d);
        println!(
            "zubero-gpu-worker listening on {} (backend={:?}, sandbox={:?}, handle={:?})",
            listener.local_addr().unwrap(),
            server.backend,
            server.sandbox,
            preferred_display_handle()
        );
        while server.running {
            match listener.accept() {
                Ok((mut stream, _)) => server.handle_connection(&mut stream),
                Err(e) => eprintln!("zubero-gpu-worker accept error: {e}"),
            }
        }
        return;
    }

    println!(
        "zubero-gpu-worker ready (backend={:?}, sandbox={:?}, handle={:?})",
        GpuBackend::Software2d,
        SandboxPolicy::for_current_os(),
        preferred_display_handle()
    );
}
