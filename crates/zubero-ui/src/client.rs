//! Lightweight IPC client bridge connecting `zubero-ui` to `zubero-vmm` and `zubero-gpu-worker`.

use std::net::TcpStream;
use zubero_gpu_proto::{
    read_frame, write_frame, ControlRequest, ControlResponse, GpuCommand, GpuResponse,
};

/// Send a single `ControlRequest` to `zubero-vmm` and return the decoded `ControlResponse`.
pub fn send_control(addr: &str, req: &ControlRequest) -> Result<ControlResponse, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &req.encode()).map_err(|e| e.to_string())?;
    let raw = read_frame(&mut stream).map_err(|e| e.to_string())?;
    ControlResponse::decode(&raw).map_err(|e| e.to_string())
}

/// Send a single `GpuCommand` to `zubero-gpu-worker` and return the decoded `GpuResponse`.
pub fn send_gpu(addr: &str, cmd: &GpuCommand) -> Result<GpuResponse, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    write_frame(&mut stream, &cmd.encode()).map_err(|e| e.to_string())?;
    let raw = read_frame(&mut stream).map_err(|e| e.to_string())?;
    GpuResponse::decode(&raw).map_err(|e| e.to_string())
}
