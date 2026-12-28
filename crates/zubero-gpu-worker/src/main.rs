use std::env;
use std::net::TcpListener;
use std::path::PathBuf;
use zubero_gpu_worker::{preferred_display_handle, GpuBackend, GpuWorkerServer, SandboxPolicy};

fn print_usage() {
    println!(
        "Usage: zubero-gpu-worker [--listen ADDR] [--backend BACKEND] [--rutabaga-lib PATH]\n\
         \n\
         Options:\n\
           --listen ADDR       Listen for ZUBR control connections (default: one-shot ready output)\n\
           --backend BACKEND   software2d (default), venus, lavapipe, or gfxstream\n\
           --rutabaga-lib PATH Path to rutabaga_gfx_ffi shared library\n\
                               (default: ZUBERO_RUTABAGA_LIB or platform library name)\n\
           -h, --help          Show this help"
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut listen_addr: Option<String> = None;
    let mut backend = GpuBackend::Software2d;
    let mut library_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                if let Some(a) = args.get(i + 1) {
                    listen_addr = Some(a.clone());
                    i += 1;
                } else {
                    eprintln!("zubero-gpu-worker: --listen requires an address");
                    std::process::exit(2);
                }
            }
            "--backend" => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("zubero-gpu-worker: --backend requires a value");
                    std::process::exit(2);
                };
                backend = match value.parse() {
                    Ok(parsed) => parsed,
                    Err(reason) => {
                        eprintln!("zubero-gpu-worker: {reason}");
                        std::process::exit(2);
                    }
                };
                i += 1;
            }
            "--rutabaga-lib" => {
                let Some(path) = args.get(i + 1) else {
                    eprintln!("zubero-gpu-worker: --rutabaga-lib requires a path");
                    std::process::exit(2);
                };
                library_path = Some(PathBuf::from(path));
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("zubero-gpu-worker: unknown argument '{other}'");
                print_usage();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let mut server = GpuWorkerServer::with_rutabaga_library(backend, library_path.as_deref());
    if let Some(reason) = &server.backend_fallback {
        eprintln!("zubero-gpu-worker: {reason}");
    }
    if let Some(runtime) = &server.rutabaga {
        println!(
            "zubero-gpu-worker: native rutabaga active (requested={}, library={}, capsets={:?})",
            backend,
            runtime.library_path(),
            runtime.capsets()
        );
    }

    if let Some(addr) = listen_addr {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
            eprintln!("zubero-gpu-worker failed to bind {addr}: {e}");
            std::process::exit(1);
        });
        println!(
            "zubero-gpu-worker listening on {} (backend={}, sandbox={:?}, handle={:?})",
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
        "zubero-gpu-worker ready (backend={}, sandbox={:?}, handle={:?})",
        server.backend,
        SandboxPolicy::for_current_os(),
        preferred_display_handle()
    );
}
