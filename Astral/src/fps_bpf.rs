// Copyright (C) 2026 Zexshia
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.
//
// fps_bpf.rs - std-only eBPF tracepoint/binder/binder_transaction FPS & jank
// reader + adaptive uclamp controller.
//
// Mirrors AZenith sysdaemon's binder tracepoint filter in-kernel without
// external crates or prebuilt .o blobs:
//   - Parses `to_proc`, `code`, `flags` field offsets and tracepoint id from
//     tracefs at runtime.
//   - Assembles a minimal classic eBPF program (compatible with Linux 4.14+)
//     that counts matching frames and jank spikes in a BPF_MAP_TYPE_ARRAY.
//   - Drives `FpsController`, which auto-detects the game's target FPS bucket
//     (30/45/60/90/120/144) and scales `uclamp_min` down when stable and up
//     quickly on FPS drops or jank spikes.

use crate::android_ffi as ffi;
use crate::{logln, logwarn};
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::time::Instant;

/// Per-frame SurfaceComposer transaction code on BLAST pipelines (same as AZenith).
const FRAME_TRANSACTION_CODE: u32 = 8;

const BPF_MAP_CREATE: i64 = 0;
const BPF_MAP_LOOKUP_ELEM: i64 = 1;
const BPF_MAP_UPDATE_ELEM: i64 = 2;
const BPF_MAP_DELETE_ELEM: i64 = 3;
const BPF_PROG_LOAD: i64 = 5;

const BPF_MAP_TYPE_HASH: u32 = 1;
const BPF_MAP_TYPE_ARRAY: u32 = 2;
const BPF_PROG_TYPE_TRACEPOINT: u32 = 5;

const PERF_TYPE_TRACEPOINT: u32 = 2;
const PERF_EVENT_IOC_ENABLE: u64 = 0x2400;
const PERF_EVENT_IOC_SET_BPF: u64 = 0x4004_2408;

const TRACEFS_ROOTS: &[&str] = &["/sys/kernel/tracing", "/sys/kernel/debug/tracing"];

#[repr(C)]
#[derive(Clone, Copy)]
struct BpfInsn {
    code: u8,
    regs: u8,
    off: i16,
    imm: i32,
}

#[repr(C)]
struct BpfAttrMapCreate {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
}

#[repr(C)]
struct BpfAttrMapElem {
    map_fd: u32,
    _pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

#[repr(C)]
struct BpfAttrProgLoad {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
}

#[repr(C)]
struct PerfEventAttr {
    type_: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
    config2: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_stack_user: u32,
    clockid: i32,
    sample_regs_intr: u64,
    aux_watermark: u32,
    sample_max_stack: u16,
    _reserved2: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BpfStats {
    frame_count: u64,
    last_ktime_ns: u64,
    jank_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinderTpLayout {
    id: u64,
    off_to_proc: i16,
    off_code: i16,
    off_flags: i16,
}

fn parse_field_offset(format_text: &str, field_name: &str) -> Option<i16> {
    let needle = format!(" {field_name};");
    for line in format_text.lines() {
        if !line.contains(&needle) {
            continue;
        }
        for part in line.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix("offset:") {
                if let Ok(off) = rest.trim().parse::<i16>() {
                    return Some(off);
                }
            }
        }
    }
    None
}

fn parse_tracepoint_layout(id_text: &str, format_text: &str) -> Option<BinderTpLayout> {
    let id = id_text.trim().parse::<u64>().ok()?;
    let off_to_proc = parse_field_offset(format_text, "to_proc")?;
    let off_code = parse_field_offset(format_text, "code")?;
    let off_flags = parse_field_offset(format_text, "flags")?;
    Some(BinderTpLayout {
        id,
        off_to_proc,
        off_code,
        off_flags,
    })
}

fn read_tracepoint_layout() -> Option<BinderTpLayout> {
    for root in TRACEFS_ROOTS {
        let base = format!("{root}/events/binder/binder_transaction");
        let Ok(id_text) = fs::read_to_string(format!("{base}/id")) else {
            continue;
        };
        let Ok(fmt_text) = fs::read_to_string(format!("{base}/format")) else {
            continue;
        };
        if let Some(layout) = parse_tracepoint_layout(&id_text, &fmt_text) {
            return Some(layout);
        }
    }
    None
}

// ---------------- Minimal eBPF assembler ----------------

const R0: u8 = 0;
const R1: u8 = 1;
const R2: u8 = 2;
const R6: u8 = 6;
const R7: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10; // frame pointer

fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> BpfInsn {
    BpfInsn {
        code,
        regs: (src << 4) | (dst & 0x0f),
        off,
        imm,
    }
}

struct BpfBuilder {
    code: Vec<BpfInsn>,
    exit_fixups: Vec<usize>,
}

impl BpfBuilder {
    fn new() -> Self {
        Self {
            code: Vec::with_capacity(64),
            exit_fixups: Vec::with_capacity(16),
        }
    }

    fn emit(&mut self, i: BpfInsn) {
        self.code.push(i);
    }

    fn emit_jmp_exit(&mut self, op: u8, dst: u8, src: u8, imm: i32) {
        self.exit_fixups.push(self.code.len());
        self.code.push(insn(op, dst, src, 0, imm));
    }

    fn emit_ld_map_fd(&mut self, dst: u8, map_fd: i32) {
        // BPF_LD | BPF_DW | BPF_IMM (0x18), src = BPF_PSEUDO_MAP_FD (1)
        self.emit(insn(0x18, dst, 1, 0, map_fd));
        self.emit(insn(0x00, 0, 0, 0, 0));
    }

    fn finish(mut self) -> Vec<BpfInsn> {
        let exit_idx = self.code.len();
        for &pos in &self.exit_fixups {
            let rel = (exit_idx as isize - pos as isize - 1) as i16;
            self.code[pos].off = rel;
        }
        // exit: r0 = 0; return
        self.emit(insn(0xb7, R0, 0, 0, 0)); // MOV64_IMM(r0, 0)
        self.emit(insn(0x95, 0, 0, 0, 0)); // EXIT
        self.code
    }
}

fn assemble_binder_prog(
    layout: BinderTpLayout,
    targets_fd: i32,
    config_fd: i32,
    stats_fd: i32,
) -> Vec<BpfInsn> {
    let mut b = BpfBuilder::new();

    // r6 = ctx
    b.emit(insn(0xbf, R6, R1, 0, 0));

    // r1 = *(u32 *)(r6 + off_flags); if (!(r1 & TF_ONE_WAY)) goto exit;
    b.emit(insn(0x61, R1, R6, layout.off_flags, 0));
    b.emit(insn(0x54, R1, 0, 0, 1)); // AND32_IMM(r1, 1)
    b.emit_jmp_exit(0x15, R1, 0, 0); // JEQ_IMM(r1, 0)

    // r0 = bpf_get_current_pid_tgid() >> 32; if (r0 == 0) goto exit;
    b.emit(insn(0x85, 0, 0, 0, 14)); // CALL bpf_get_current_pid_tgid
    b.emit(insn(0x77, R0, 0, 0, 32)); // RSH64_IMM(r0, 32)
    b.emit_jmp_exit(0x15, R0, 0, 0); // JEQ_IMM(r0, 0)

    // *(u32 *)(fp - 4) = sender_tgid; lookup TARGETS
    b.emit(insn(0x63, R10, R0, -4, 0)); // STX_MEM_W(r10, r0, -4)
    b.emit_ld_map_fd(R1, targets_fd);
    b.emit(insn(0xbf, R2, R10, 0, 0));
    b.emit(insn(0x07, R2, 0, 0, -4));
    b.emit(insn(0x85, 0, 0, 0, 1)); // CALL bpf_map_lookup_elem
    b.emit_jmp_exit(0x15, R0, 0, 0);
    b.emit(insn(0x71, R1, R0, 0, 0)); // LDX_MEM_B(r1, r0, 0)
    b.emit_jmp_exit(0x15, R1, 0, 0);

    // lookup CONFIG[0] (surfaceflinger tgid)
    b.emit(insn(0x62, R10, 0, -4, 0)); // ST_MEM_W(r10, -4, 0)
    b.emit_ld_map_fd(R1, config_fd);
    b.emit(insn(0xbf, R2, R10, 0, 0));
    b.emit(insn(0x07, R2, 0, 0, -4));
    b.emit(insn(0x85, 0, 0, 0, 1));
    b.emit_jmp_exit(0x15, R0, 0, 0);
    b.emit(insn(0x61, R7, R0, 0, 0)); // r7 = sf_tgid
    b.emit_jmp_exit(0x15, R7, 0, 0);
    b.emit(insn(0x61, R1, R6, layout.off_to_proc, 0)); // r1 = tp->to_proc
    b.emit_jmp_exit(0x5d, R1, R7, 0); // JNE_REG(r1, r7)

    // lookup CONFIG[1] (frame transaction code)
    b.emit(insn(0x62, R10, 0, -4, 1)); // ST_MEM_W(r10, -4, 1)
    b.emit_ld_map_fd(R1, config_fd);
    b.emit(insn(0xbf, R2, R10, 0, 0));
    b.emit(insn(0x07, R2, 0, 0, -4));
    b.emit(insn(0x85, 0, 0, 0, 1));
    b.emit_jmp_exit(0x15, R0, 0, 0);
    b.emit(insn(0x61, R7, R0, 0, 0)); // r7 = frame_code
    b.emit(insn(0x61, R1, R6, layout.off_code, 0)); // r1 = tp->code
    b.emit_jmp_exit(0x5d, R1, R7, 0); // JNE_REG(r1, r7)

    // lookup STATS[0]
    b.emit(insn(0x62, R10, 0, -4, 0));
    b.emit_ld_map_fd(R1, stats_fd);
    b.emit(insn(0xbf, R2, R10, 0, 0));
    b.emit(insn(0x07, R2, 0, 0, -4));
    b.emit(insn(0x85, 0, 0, 0, 1));
    b.emit_jmp_exit(0x15, R0, 0, 0);
    b.emit(insn(0xbf, R7, R0, 0, 0)); // r7 = &stats

    // atomic_add(&stats.frame_count, 1)
    b.emit(insn(0xb7, R1, 0, 0, 1));
    b.emit(insn(0xdb, R7, R1, 0, 0)); // XADD_DW(r7 + 0, r1)

    // r8 = bpf_ktime_get_ns(); r9 = stats.last_ktime_ns; stats.last_ktime_ns = r8
    b.emit(insn(0x85, 0, 0, 0, 5)); // CALL bpf_ktime_get_ns
    b.emit(insn(0xbf, R8, R0, 0, 0));
    b.emit(insn(0x79, R9, R7, 8, 0)); // LDX_MEM_DW(r9, r7, 8)
    b.emit(insn(0x7b, R7, R8, 8, 0)); // STX_MEM_DW(r7, r8, 8)
    b.emit_jmp_exit(0x15, R9, 0, 0); // first frame
    b.emit_jmp_exit(0xbd, R8, R9, 0); // JLE_REG(r8, r9)
    b.emit(insn(0x1f, R8, R9, 0, 0)); // SUB64_REG(r8, r9) -> delta_ns

    // lookup CONFIG[2] (jank_thresh_ns as u32; 0 disables jank counter)
    b.emit(insn(0x62, R10, 0, -4, 2));
    b.emit_ld_map_fd(R1, config_fd);
    b.emit(insn(0xbf, R2, R10, 0, 0));
    b.emit(insn(0x07, R2, 0, 0, -4));
    b.emit(insn(0x85, 0, 0, 0, 1));
    b.emit_jmp_exit(0x15, R0, 0, 0);
    b.emit(insn(0x61, R1, R0, 0, 0)); // r1 = jank_thresh_ns
    b.emit_jmp_exit(0x15, R1, 0, 0);
    b.emit_jmp_exit(0xbd, R8, R1, 0); // delta_ns <= jank_thresh_ns -> not jank

    // Ignore long pauses (> 500ms, e.g. loading screens)
    b.emit(insn(0xb7, R2, 0, 0, 500_000_000));
    b.emit_jmp_exit(0x2d, R8, R2, 0); // JGT_REG(r8, r2)

    // atomic_add(&stats.jank_count, 1)
    b.emit(insn(0xb7, R1, 0, 0, 1));
    b.emit(insn(0xdb, R7, R1, 16, 0)); // XADD_DW(r7 + 16, r1)

    b.finish()
}

// ---------------- BPF syscall wrappers ----------------

fn bpf_syscall<T>(cmd: i64, attr: &mut T) -> i32 {
    unsafe {
        ffi::syscall(
            ffi::NR_BPF,
            cmd,
            attr as *mut T as *mut c_void,
            std::mem::size_of::<T>() as i64,
        ) as i32
    }
}

fn create_map(map_type: u32, key_size: u32, value_size: u32, max_entries: u32) -> Option<i32> {
    let mut attr = BpfAttrMapCreate {
        map_type,
        key_size,
        value_size,
        max_entries,
        map_flags: 0,
    };
    let fd = bpf_syscall(BPF_MAP_CREATE, &mut attr);
    (fd >= 0).then_some(fd)
}

fn map_update<K, V>(map_fd: i32, key: &K, value: &V) -> bool {
    let mut attr = BpfAttrMapElem {
        map_fd: map_fd as u32,
        _pad: 0,
        key: key as *const K as u64,
        value: value as *const V as u64,
        flags: 0,
    };
    bpf_syscall(BPF_MAP_UPDATE_ELEM, &mut attr) == 0
}

fn map_delete<K>(map_fd: i32, key: &K) -> bool {
    let mut attr = BpfAttrMapElem {
        map_fd: map_fd as u32,
        _pad: 0,
        key: key as *const K as u64,
        value: 0,
        flags: 0,
    };
    bpf_syscall(BPF_MAP_DELETE_ELEM, &mut attr) == 0
}

fn map_lookup<K, V>(map_fd: i32, key: &K, value: &mut V) -> bool {
    let mut attr = BpfAttrMapElem {
        map_fd: map_fd as u32,
        _pad: 0,
        key: key as *const K as u64,
        value: value as *mut V as u64,
        flags: 0,
    };
    bpf_syscall(BPF_MAP_LOOKUP_ELEM, &mut attr) == 0
}

fn load_tracepoint_prog(insns: &[BpfInsn]) -> Option<i32> {
    let license = b"GPL\0";
    let mut attr = BpfAttrProgLoad {
        prog_type: BPF_PROG_TYPE_TRACEPOINT,
        insn_cnt: insns.len() as u32,
        insns: insns.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 0,
        log_size: 0,
        log_buf: 0,
        kern_version: 0,
        prog_flags: 0,
    };
    let fd = bpf_syscall(BPF_PROG_LOAD, &mut attr);
    if fd >= 0 {
        return Some(fd);
    }

    // Retry with verifier log enabled so device logs show why the kernel rejected it.
    let mut log_buf = vec![0u8; 8192];
    let mut attr_log = BpfAttrProgLoad {
        prog_type: BPF_PROG_TYPE_TRACEPOINT,
        insn_cnt: insns.len() as u32,
        insns: insns.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 1,
        log_size: log_buf.len() as u32,
        log_buf: log_buf.as_mut_ptr() as u64,
        kern_version: 0,
        prog_flags: 0,
    };
    let _ = bpf_syscall(BPF_PROG_LOAD, &mut attr_log);
    let end = log_buf.iter().position(|&b| b == 0).unwrap_or(log_buf.len());
    let msg = String::from_utf8_lossy(&log_buf[..end]);
    let tail: String = msg
        .lines()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");
    if !tail.is_empty() {
        logwarn!("astralopt: eBPF verifier rejected binder_transaction prog: {tail}");
    }
    None
}

fn attach_tracepoint_cpu(tp_id: u64, prog_fd: i32, cpu: i32) -> Option<i32> {
    let mut attr = PerfEventAttr {
        type_: PERF_TYPE_TRACEPOINT,
        size: std::mem::size_of::<PerfEventAttr>() as u32,
        config: tp_id,
        sample_period: 1,
        sample_type: 0,
        read_format: 0,
        flags: 0,
        wakeup_events: 1,
        bp_type: 0,
        config1: 0,
        config2: 0,
        branch_sample_type: 0,
        sample_regs_user: 0,
        sample_stack_user: 0,
        clockid: 0,
        sample_regs_intr: 0,
        aux_watermark: 0,
        sample_max_stack: 0,
        _reserved2: 0,
    };
    let pfd = unsafe {
        ffi::syscall(
            ffi::NR_PERF_EVENT_OPEN,
            &mut attr as *mut PerfEventAttr as *mut c_void,
            -1i64,
            cpu as i64,
            -1i64,
            0i64,
        ) as i32
    };
    if pfd < 0 {
        return None;
    }
    let ok = unsafe {
        ffi::ioctl(pfd, PERF_EVENT_IOC_SET_BPF, prog_fd) == 0
            && ffi::ioctl(pfd, PERF_EVENT_IOC_ENABLE, 0i32) == 0
    };
    if ok {
        Some(pfd)
    } else {
        unsafe { ffi::close(pfd) };
        None
    }
}

fn bump_memlock() {
    let lim = ffi::Rlimit {
        rlim_cur: ffi::RLIM_INFINITY,
        rlim_max: ffi::RLIM_INFINITY,
    };
    unsafe {
        ffi::setrlimit(ffi::RLIMIT_MEMLOCK, &lim);
    }
}

fn surfaceflinger_pid() -> Option<u32> {
    let rd = fs::read_dir("/proc").ok()?;
    for entry in rd.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
            if comm.trim() == "surfaceflinger" {
                return Some(pid);
            }
        }
    }
    None
}

// ---------------- Live BPF FPS reader ----------------

pub struct FpsBpf {
    targets_fd: i32,
    config_fd: i32,
    stats_fd: i32,
    prog_fd: i32,
    perf_fd: i32,
    active_targets: HashSet<u32>,
    sf_pid: u32,
}

impl FpsBpf {
    /// Initializes and attaches the `binder_transaction` eBPF tracepoint across
    /// `cpus`. Returns `None` gracefully on kernels that disallow BPF or lack
    /// the tracepoint.
    pub fn init(cpus: &[i32]) -> Option<Self> {
        let Some(layout) = read_tracepoint_layout() else {
            logwarn!("astralopt: binder_transaction tracepoint not found in tracefs, adaptive FPS disabled");
            return None;
        };
        bump_memlock();

        let targets_fd = create_map(BPF_MAP_TYPE_HASH, 4, 1, 16)?;
        let config_fd = match create_map(BPF_MAP_TYPE_ARRAY, 4, 4, 4) {
            Some(fd) => fd,
            None => {
                unsafe { ffi::close(targets_fd) };
                return None;
            }
        };
        let stats_fd = match create_map(BPF_MAP_TYPE_ARRAY, 4, 24, 1) {
            Some(fd) => fd,
            None => {
                unsafe {
                    ffi::close(targets_fd);
                    ffi::close(config_fd);
                }
                return None;
            }
        };

        let insns = assemble_binder_prog(layout, targets_fd, config_fd, stats_fd);
        let Some(prog_fd) = load_tracepoint_prog(&insns) else {
            logwarn!("astralopt: eBPF binder tracepoint load failed (kernel/SELinux), adaptive FPS disabled");
            unsafe {
                ffi::close(targets_fd);
                ffi::close(config_fd);
                ffi::close(stats_fd);
            }
            return None;
        };

        // For PERF_TYPE_TRACEPOINT + PERF_EVENT_IOC_SET_BPF with pid=-1,
        // attaching once on a single online CPU hooks the tracepoint globally.
        let attach_cpu = cpus.first().copied().unwrap_or(0);
        let Some(perf_fd) = attach_tracepoint_cpu(layout.id, prog_fd, attach_cpu) else {
            logwarn!("astralopt: eBPF binder tracepoint attach failed, adaptive FPS disabled");
            unsafe {
                ffi::close(prog_fd);
                ffi::close(targets_fd);
                ffi::close(config_fd);
                ffi::close(stats_fd);
            }
            return None;
        };

        let _ = map_update(config_fd, &1u32, &FRAME_TRANSACTION_CODE);
        let sf_pid = surfaceflinger_pid().unwrap_or(0);
        if sf_pid != 0 {
            let _ = map_update(config_fd, &0u32, &sf_pid);
        }

        logln!(
            "astralopt: eBPF binder FPS tracepoint active (sf_pid={} tp_id={})",
            sf_pid,
            layout.id
        );

        Some(Self {
            targets_fd,
            config_fd,
            stats_fd,
            prog_fd,
            perf_fd,
            active_targets: HashSet::new(),
            sf_pid,
        })
    }

    pub fn sync_targets(&mut self, pids: &[i32]) {
        if self.sf_pid == 0 {
            if let Some(sf) = surfaceflinger_pid() {
                self.sf_pid = sf;
                let _ = map_update(self.config_fd, &0u32, &sf);
            }
        }
        let wanted: HashSet<u32> = pids.iter().filter(|&&p| p > 0).map(|&p| p as u32).collect();
        let stale: Vec<u32> = self
            .active_targets
            .iter()
            .copied()
            .filter(|p| !wanted.contains(p))
            .collect();
        for p in stale {
            let _ = map_delete(self.targets_fd, &p);
            self.active_targets.remove(&p);
        }
        for p in wanted {
            if self.active_targets.insert(p) {
                let _ = map_update(self.targets_fd, &p, &1u8);
            }
        }
    }

    pub fn clear_targets(&mut self) {
        for p in self.active_targets.drain() {
            let _ = map_delete(self.targets_fd, &p);
        }
    }

    pub fn set_jank_threshold_ns(&self, thresh_ns: u32) {
        let _ = map_update(self.config_fd, &2u32, &thresh_ns);
    }

    fn read_stats(&self) -> Option<(u64, u64)> {
        let mut st = BpfStats::default();
        if map_lookup(self.stats_fd, &0u32, &mut st) {
            Some((st.frame_count, st.jank_count))
        } else {
            None
        }
    }
}

impl Drop for FpsBpf {
    fn drop(&mut self) {
        self.clear_targets();
        unsafe {
            ffi::close(self.perf_fd);
            ffi::close(self.prog_fd);
            ffi::close(self.targets_fd);
            ffi::close(self.config_fd);
            ffi::close(self.stats_fd);
        }
    }
}

// ---------------- Adaptive uclamp controller ----------------

const TARGET_BUCKETS: &[u32] = &[30, 45, 60, 90, 120, 144];
const SCALE_MIN_PCT: u32 = 35;
const SCALE_MAX_PCT: u32 = 125;
const SCALE_STEP_DOWN: u32 = 8;
const STABLE_TICKS_FOR_STEP_DOWN: u32 = 5;
const IDLE_TICKS_FOR_DROP: u32 = 3;
const RT_ESCALATE_TICKS: u32 = 2;
const RT_RELAX_TICKS: u32 = 8;

/// Changes emitted by `FpsController::tick()` when adaptive tuning should react.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FpsUpdate {
    pub scale_pct: Option<u32>,
    pub rt_boost: Option<bool>,
}

pub struct FpsController {
    enabled: bool,
    bpf: Option<FpsBpf>,
    last_time: Option<Instant>,
    last_frames: u64,
    last_janks: u64,
    target_fps: u32,
    stable_ticks: u32,
    idle_ticks: u32,
    pi_integral: f32,
    scale_pct: u32,
    heavy_jank_ticks: u32,
    rt_stable_ticks: u32,
    rt_boosted: bool,
    stable_scale_ewma: u32,
    stable_samples: u32,
    recent_fps: Vec<u32>,
}

impl FpsController {
    pub fn new(cpus: &[i32], enabled: bool) -> Self {
        let bpf = if enabled { FpsBpf::init(cpus) } else { None };
        Self {
            enabled,
            bpf,
            last_time: None,
            last_frames: 0,
            last_janks: 0,
            target_fps: 60,
            stable_ticks: 0,
            idle_ticks: 0,
            pi_integral: 0.0,
            scale_pct: 100,
            heavy_jank_ticks: 0,
            rt_stable_ticks: 0,
            rt_boosted: false,
            stable_scale_ewma: 100,
            stable_samples: 0,
            recent_fps: Vec::with_capacity(32),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.reset();
        }
    }

    /// Seeds the controller from a previously learned per-game profile so the
    /// session starts at the right target FPS and sweet-spot uclamp scale.
    pub fn seed_from_profile(&mut self, target_fps: u32, scale_pct: u32) {
        self.target_fps = target_fps.clamp(30, 144);
        self.scale_pct = scale_pct.clamp(SCALE_MIN_PCT, SCALE_MAX_PCT);
        self.stable_scale_ewma = self.scale_pct;
        if let Some(ref bpf) = self.bpf {
            bpf.set_jank_threshold_ns(jank_threshold_ns(self.target_fps));
        }
    }

    /// Returns `(target_fps, ewma_sweet_spot_scale)` if enough stable gameplay
    /// samples were observed during this session.
    pub fn learned_summary(&self) -> Option<(u32, u32)> {
        (self.stable_samples >= 5).then_some((self.target_fps, self.stable_scale_ewma))
    }

    pub fn reset(&mut self) {
        if let Some(ref mut bpf) = self.bpf {
            bpf.clear_targets();
        }
        self.last_time = None;
        self.last_frames = 0;
        self.last_janks = 0;
        self.target_fps = 60;
        self.stable_ticks = 0;
        self.idle_ticks = 0;
        self.pi_integral = 0.0;
        self.scale_pct = 100;
        self.heavy_jank_ticks = 0;
        self.rt_stable_ticks = 0;
        self.rt_boosted = false;
        self.stable_scale_ewma = 100;
        self.stable_samples = 0;
        self.recent_fps.clear();
    }

    /// Samples live FPS + jank for `pids` and returns any recommended
    /// `uclamp_min` percentage or frame-aware RT scope change.
    pub fn tick(&mut self, pids: &[i32]) -> FpsUpdate {
        if !self.enabled {
            return FpsUpdate::default();
        }
        let Some((frames, janks)) = (|| {
            let bpf = self.bpf.as_mut()?;
            bpf.sync_targets(pids);
            bpf.read_stats()
        })() else {
            return FpsUpdate::default();
        };
        let now = Instant::now();

        let Some(prev_t) = self.last_time else {
            self.last_time = Some(now);
            self.last_frames = frames;
            self.last_janks = janks;
            if let Some(ref bpf) = self.bpf {
                bpf.set_jank_threshold_ns(jank_threshold_ns(self.target_fps));
            }
            return FpsUpdate::default();
        };

        let elapsed_ms = now.duration_since(prev_t).as_millis() as u64;
        if elapsed_ms < 900 {
            return FpsUpdate::default();
        }
        self.last_time = Some(now);
        let df = frames.saturating_sub(self.last_frames);
        let dj = janks.saturating_sub(self.last_janks);
        self.last_frames = frames;
        self.last_janks = janks;

        let fps = ((df.saturating_mul(1000)) / elapsed_ms) as u32;
        let prev_target = self.target_fps;
        let upd = self.step_policy(fps, dj);
        if self.target_fps != prev_target {
            if let Some(ref bpf) = self.bpf {
                bpf.set_jank_threshold_ns(jank_threshold_ns(self.target_fps));
            }
            logln!(
                "astralopt: fps target updated {} -> {} (live={}fps)",
                prev_target,
                self.target_fps,
                fps
            );
        }
        if let Some(scale) = upd.scale_pct {
            logln!(
                "astralopt: fps={} target={} jank={} -> uclamp_scale={}%",
                fps,
                self.target_fps,
                dj,
                scale
            );
        }
        if let Some(rt_on) = upd.rt_boost {
            logln!(
                "astralopt: frame-aware RT {} (fps={} target={} jank={})",
                if rt_on { "Prime -> PrimeBig" } else { "PrimeBig -> Prime" },
                fps,
                self.target_fps,
                dj
            );
        }
        upd
    }

    /// Pure state transition for unit testing: updates target bucket, scale,
    /// and frame-aware RT escalation.
    fn step_policy(&mut self, fps: u32, jank_delta: u64) -> FpsUpdate {
        if fps >= 15 {
            self.recent_fps.push(fps);
            if self.recent_fps.len() > 20 {
                self.recent_fps.remove(0);
            }
            if self.recent_fps.len() >= 4 {
                self.target_fps = estimate_target_fps(&self.recent_fps);
            }
        }

        let prev_scale = self.scale_pct;
        let prev_rt = self.rt_boosted;

        if fps < 15 {
            // Loading / menu idle: drop RT immediately, and jump scale to floor
            // once idle persists for IDLE_TICKS_FOR_DROP seconds (avoids 7x force refreshes).
            self.stable_ticks = 0;
            self.heavy_jank_ticks = 0;
            self.rt_stable_ticks = 0;
            self.pi_integral = 0.0;
            self.rt_boosted = false;
            self.idle_ticks = self.idle_ticks.saturating_add(1);
            if self.idle_ticks >= IDLE_TICKS_FOR_DROP {
                self.scale_pct = SCALE_MIN_PCT;
            }
        } else {
            self.idle_ticks = 0;
            let ok_floor = (self.target_fps * 95) / 100;
            let heavy_floor = (self.target_fps * 85) / 100;
            if fps < ok_floor || jank_delta > 0 {
                self.stable_ticks = 0;
                self.rt_stable_ticks = 0;
                let target_f = self.target_fps.max(1) as f32;
                let fps_deficit = ((target_f - fps as f32) / target_f).max(0.0);
                let jank_term = (jank_delta as f32 * 0.04).min(0.40);
                let err = (fps_deficit + jank_term).min(1.0);
                self.pi_integral = (self.pi_integral + err * 0.5).min(1.0);
                let step = (err * 80.0 + self.pi_integral * 15.0).round().clamp(5.0, 35.0) as u32;
                self.scale_pct = (self.scale_pct + step).min(SCALE_MAX_PCT);
            } else {
                self.pi_integral = (self.pi_integral * 0.6).max(0.0);
                self.stable_ticks += 1;
                self.stable_samples = self.stable_samples.saturating_add(1);
                self.stable_scale_ewma = if self.stable_samples == 1 {
                    self.scale_pct
                } else {
                    (self.stable_scale_ewma * 3 + self.scale_pct) / 4
                };
                if self.stable_ticks >= STABLE_TICKS_FOR_STEP_DOWN {
                    self.stable_ticks = 0;
                    self.scale_pct = self
                        .scale_pct
                        .saturating_sub(SCALE_STEP_DOWN)
                        .max(SCALE_MIN_PCT);
                }
                if self.rt_boosted {
                    self.rt_stable_ticks += 1;
                    if self.rt_stable_ticks >= RT_RELAX_TICKS {
                        self.rt_stable_ticks = 0;
                        self.rt_boosted = false;
                    }
                }
            }

            if fps < heavy_floor || jank_delta >= 3 {
                self.heavy_jank_ticks += 1;
                if !self.rt_boosted && self.heavy_jank_ticks >= RT_ESCALATE_TICKS {
                    self.rt_boosted = true;
                }
            } else {
                self.heavy_jank_ticks = 0;
            }
        }

        FpsUpdate {
            scale_pct: (self.scale_pct != prev_scale).then_some(self.scale_pct),
            rt_boost: (self.rt_boosted != prev_rt).then_some(self.rt_boosted),
        }
    }
}

fn jank_threshold_ns(target_fps: u32) -> u32 {
    let fps = target_fps.max(30) as u64;
    // 1.35x target frame budget (e.g. ~22.5 ms for 60 FPS, ~11.2 ms for 120 FPS).
    ((1_350_000_000u64) / fps).min(u32::MAX as u64) as u32
}

fn estimate_target_fps(samples: &[u32]) -> u32 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    // 90th percentile ignores transient drops while avoiding single-sample spikes.
    let idx = ((sorted.len() - 1) * 9) / 10;
    let p90 = sorted[idx];
    for &bucket in TARGET_BUCKETS {
        if p90 <= bucket + 4 {
            return bucket;
        }
    }
    *TARGET_BUCKETS.last().unwrap_or(&120)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binder_tracepoint_format() {
        let fmt = "\
name: binder_transaction
ID: 412
format:
\tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;
\tfield:int to_proc;\toffset:16;\tsize:4;\tsigned:1;
\tfield:unsigned int code;\toffset:28;\tsize:4;\tsigned:0;
\tfield:unsigned int flags;\toffset:32;\tsize:4;\tsigned:0;
";
        let l = parse_tracepoint_layout("412\n", fmt).unwrap();
        assert_eq!(
            l,
            BinderTpLayout {
                id: 412,
                off_to_proc: 16,
                off_code: 28,
                off_flags: 32,
            }
        );
    }

    #[test]
    fn assembled_bpf_ends_with_return_zero_and_valid_jumps() {
        let layout = BinderTpLayout {
            id: 412,
            off_to_proc: 16,
            off_code: 28,
            off_flags: 32,
        };
        let prog = assemble_binder_prog(layout, 3, 4, 5);
        assert!(prog.len() > 30 && prog.len() < 100);
        assert_eq!(prog[prog.len() - 2].code, 0xb7); // MOV64_IMM r0, 0
        assert_eq!(prog[prog.len() - 1].code, 0x95); // EXIT
    }

    fn test_ctrl() -> FpsController {
        FpsController {
            enabled: true,
            bpf: None,
            last_time: None,
            last_frames: 0,
            last_janks: 0,
            target_fps: 60,
            stable_ticks: 0,
            idle_ticks: 0,
            pi_integral: 0.0,
            scale_pct: 100,
            heavy_jank_ticks: 0,
            rt_stable_ticks: 0,
            rt_boosted: false,
            stable_scale_ewma: 100,
            stable_samples: 0,
            recent_fps: Vec::new(),
        }
    }

    #[test]
    fn adaptive_controller_steps_down_when_stable_and_up_on_drop() {
        let mut ctrl = test_ctrl();
        // 5 consecutive stable 60 FPS ticks -> steps down to 92%.
        for _ in 0..4 {
            assert_eq!(ctrl.step_policy(60, 0).scale_pct, None);
        }
        assert_eq!(ctrl.step_policy(60, 0).scale_pct, Some(92));
        // Heavy drop twice -> PI ramps uclamp & escalates RT to PrimeBig.
        let u1 = ctrl.step_policy(48, 3);
        assert!(u1.scale_pct.unwrap() > 110);
        assert_eq!(u1.rt_boost, None);
        let u2 = ctrl.step_policy(48, 3);
        assert_eq!(u2.scale_pct, Some(SCALE_MAX_PCT));
        assert_eq!(u2.rt_boost, Some(true));
        // 8 consecutive stable 60 FPS ticks -> relaxes RT back to Prime.
        for _ in 0..7 {
            assert_eq!(ctrl.step_policy(60, 0).rt_boost, None);
        }
        assert_eq!(ctrl.step_policy(60, 0).rt_boost, Some(false));
    }

    #[test]
    fn pi_controller_is_proportional_and_idle_debounces() {
        let mut mild = test_ctrl();
        mild.scale_pct = 60;
        let mild_step = mild.step_policy(56, 0).scale_pct.unwrap() - 60;

        let mut severe = test_ctrl();
        severe.scale_pct = 60;
        let severe_step = severe.step_policy(35, 5).scale_pct.unwrap() - 60;
        assert!(severe_step > mild_step * 2);

        // Idle debounce: no change for first 2 ticks, single jump to floor on tick 3.
        let mut idle = test_ctrl();
        assert_eq!(idle.step_policy(0, 0).scale_pct, None);
        assert_eq!(idle.step_policy(0, 0).scale_pct, None);
        assert_eq!(idle.step_policy(0, 0).scale_pct, Some(SCALE_MIN_PCT));
    }

    #[test]
    fn estimates_standard_target_buckets() {
        assert_eq!(estimate_target_fps(&[29, 30, 30, 30, 28]), 30);
        assert_eq!(estimate_target_fps(&[58, 60, 60, 59, 60]), 60);
        assert_eq!(estimate_target_fps(&[88, 90, 90, 89, 91]), 90);
        assert_eq!(estimate_target_fps(&[115, 120, 119, 120, 120]), 120);
    }
}
