use base64::Engine;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::exports::vpod::sandbox::executor::{
    ExecMode, ExecutionResult, SliceOutput, TraceOptions as WitTraceOptions,
};
use crate::repl;
use crate::vm;

use machine::machine_bus::MachineBus;
use machine::trace::{DEFAULT_BUFFER_BYTES, TraceOptions};
use machine::virtio::network_policy::NetworkPolicy;
use machine::virtio::secrets::SecretBinding;
use riscv_core::Hart;

const PYRUNNER_SENTINEL: &str = "---VPOD_DONE---";

const MAX_INLINE_EXEC: usize = 1900;
const STAGE_CHUNK: usize = 1500;
const STAGE_PATH: &str = "/tmp/.vpod_cmd";
const STDIN_PATH: &str = "/tmp/.vpod_stdin";

const STDIN_STAGE_CHUNK: usize = STAGE_CHUNK;

const PYRUNNER_MAX_LINE: usize = 3800;
const PYRUNNER_STAGE_CHUNK: usize = 2500;

const SHELL_PROMPT_SENTINEL: &[u8] = b"\x1fvpod\x1f";

const WORKING_DIRECTORY_MARKER: &str = "vpod-cwd ";
const TRACE_START_TIMEOUT_SECONDS: u64 = 15;
const TRACE_START_COMMAND: &str = "echo 2 > /proc/sys/kernel/io_uring_disabled 2>/dev/null; \
     ( for p in /proc/[0-9]*; do \
     cd -P \"$p/cwd\" 2>/dev/null && echo \"vpod-cwd ${p#/proc/} $PWD\"; \
     done ) 2>/dev/null\n";

const AOT_MISMATCH_PROBE_THRESHOLD: u64 = 64;

const ENV_VALUE_CHUNK: usize = 400; //for secret/env api

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn env_statements(env: &[(String, String)]) -> Vec<String> {
    let mut statements = Vec::new();

    for (name, value) in env {
        let mut chunks = value
            .as_bytes()
            .chunks(ENV_VALUE_CHUNK)
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned());

        let first = chunks.next().unwrap_or_default();
        statements.push(format!("export {}={}", name, shell_quote(&first)));

        for chunk in chunks {
            statements.push(format!("{0}=\"${0}\"{1}", name, shell_quote(&chunk)));
        }
    }

    statements
}

fn apply_env_to_shell(
    bus: &mut MachineBus,
    hart: &mut Hart,
    prompt: &[u8],
    env: &[(String, String)],
) {
    let mut line = String::new();

    for statement in env_statements(env) {
        if !line.is_empty() && line.len() + statement.len() + 2 > MAX_INLINE_EXEC {
            run_shell_line(bus, hart, prompt, &line);
            line.clear();
        }

        if !line.is_empty() {
            line.push_str("; ");
        }
        line.push_str(&statement);
    }

    if !line.is_empty() {
        run_shell_line(bus, hart, prompt, &line);
    }
}

fn run_shell_line(bus: &mut MachineBus, hart: &mut Hart, prompt: &[u8], line: &str) {
    for byte in line.bytes() {
        bus.uart.push_rx(byte);
    }
    bus.uart.push_rx(b'\n');

    repl::wait_for_prompt(bus, hart, prompt);
    bus.uart.drain_tx();
}

fn apply_env_to_pyrunner(bus: &mut MachineBus, hart: &mut Hart, env: &[(String, String)]) {
    let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text.as_bytes());

    let pairs: Vec<String> = env
        .iter()
        .map(|(name, value)| {
            format!(
                "_d(\"{}\").decode(): _d(\"{}\").decode()",
                encode(name),
                encode(value)
            )
        })
        .collect();

    let source = format!(
        "import os\nfrom base64 import b64decode as _d\nos.environ.update({{{}}})\ndel _d\n",
        pairs.join(", ")
    );

    let encoded = base64::engine::general_purpose::STANDARD.encode(source.as_bytes());
    for byte in encoded.bytes() {
        bus.uart_data.push_rx(byte);
    }
    bus.uart_data.push_rx(b'\n');

    repl::capture_output(bus, hart, b"", 30, false, Some(PYRUNNER_SENTINEL), true);
    bus.uart_stderr.drain_tx();
    bus.uart_ctrl.drain_tx();
}

fn warn_if_aot_mismatch(hart: &Hart) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    if !hart.blocks.aot_enabled() {
        return;
    }
    let (probes, matches) = hart.blocks.aot_match_stats();
    if probes >= AOT_MISMATCH_PROBE_THRESHOLD
        && matches == 0
        && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        eprintln!(
            "[vpod] warning: the bundled AOT module does not match this snapshot; \
             running at interpreter speed. Upgrade the vpod package or re-pull \
             the snapshot so the two agree."
        );
    }
}

pub struct Session {
    pub bus: MachineBus,
    pub hart: Hart,
    pub prompt: Vec<u8>,
    pub is_shell: bool,
    pub is_pyrunner: bool,
    pub has_pyrunner: bool,
    pub pyrunner_dirty: bool,
    pub pyrunner_reseeded: bool,
    pub shell_lost: bool,
    pub exec: Option<repl::ExecState>,
    pub staged_stdin: Vec<u8>,
    pub env: Vec<(String, String)>,
}

fn recover_shell(session: &mut Session) {
    session.bus.uart.push_rx(0x03);
    let mut recovered = repl::wait_for_prompt(&mut session.bus, &mut session.hart, &session.prompt);

    if !recovered {
        session.bus.uart.push_rx(0x04);
        recovered = repl::wait_for_prompt(&mut session.bus, &mut session.hart, &session.prompt);
    }

    if recovered {
        repl::absorb_stray_prompt(&mut session.bus, &mut session.hart, &session.prompt);
    }

    session.bus.uart.drain_tx();
    session.bus.uart_stderr.drain_tx();
    session.bus.uart_ctrl.drain_tx();

    session.shell_lost = !recovered;
}

pub const EXIT_POWERED_OFF: u32 = 256;

const POWERED_OFF_MESSAGE: &str = "vpod: the guest powered itself off, so this sandbox has no machine left \
     to run on. Create a new sandbox; nothing in this one, `code.run` included, can \
     run again.";

const POWERED_OFF_NOTE: &str =
    "vpod: the guest powered off before this command reported an exit status.";

const SHELL_LOST_MESSAGE: &str = "vpod: the shell did not come back from a timed-out command. Something that \
     ignores Ctrl-C was left in the foreground, an interactive python3 or a \
     pager for instance. This sandbox cannot run further commands, so create a \
     new one; `code.run` is unaffected.";

fn begin_shell_exec(session: &mut Session, code: String, timeout_secs: u64, mode: ExecMode) {
    if session.exec.take().is_some() {
        recover_shell(session);
    }

    let code = if session.is_shell && code.len() > MAX_INLINE_EXEC {
        stage_long_command(session, &code)
    } else {
        code
    };

    let pending_stdin = std::mem::take(&mut session.staged_stdin);
    let staged = !pending_stdin.is_empty() && session.is_shell && mode == ExecMode::Piped;
    if staged {
        stage_stdin(session, &pending_stdin);
    }

    let cmd = if session.is_shell {
        match mode {
            ExecMode::Closed => format!("{{\n{code}\n}} </dev/null 2>/dev/ttyS1\n"),
            ExecMode::Piped if staged => format!(
                "{{\n\
                 rm -f {STDIN_PATH}\n\
                 {code}\n\
                 }} < {STDIN_PATH} 2>/dev/ttyS1\n"
            ),
            ExecMode::Piped => format!("{{\n{code}\n}} 2>/dev/ttyS1\n"),
            ExecMode::Terminal => format!(
                "{{\n\
                 stty icanon -echo\n\
                 {code}\n\
                 }} 2>&1; __vpod_rc=$?; stty -icanon min 0 time 0; cat >/dev/null; \
                 stty icanon -echo; (exit $__vpod_rc)\n"
            ),
        }
    } else {
        format!("{code}\n")
    };

    for byte in cmd.bytes() {
        session.bus.uart.push_rx(byte);
    }

    if mode == ExecMode::Terminal {
        for byte in &pending_stdin {
            session.bus.uart.push_rx(*byte);
        }
    }

    session.exec = Some(repl::ExecState::with_mode(
        timeout_secs,
        mode == ExecMode::Terminal,
    ));
}

fn prepare_tracing(session: &mut Session) {
    if !session.is_shell || session.shell_lost || session.exec.is_some() {
        return;
    }

    session.bus.uart.drain_tx();
    for byte in TRACE_START_COMMAND.bytes() {
        session.bus.uart.push_rx(byte);
    }

    let prompt = session.prompt.clone();
    let output = repl::capture_output(
        &mut session.bus,
        &mut session.hart,
        &prompt,
        TRACE_START_TIMEOUT_SECONDS,
        true,
        None,
        false,
    );
    repl::drain_ctrl_with_grace(&mut session.bus, &mut session.hart);
    session.bus.uart.drain_tx();
    session.bus.uart_stderr.drain_tx();

    for line in output.lines() {
        let Some(reported) = line.trim().strip_prefix(WORKING_DIRECTORY_MARKER) else {
            continue;
        };
        let Some((process_id, path)) = reported.split_once(' ') else {
            continue;
        };
        if let Ok(process_id) = process_id.parse::<u32>()
            && path.starts_with('/')
        {
            session
                .bus
                .seed_trace_working_directory(process_id, path.to_string());
        }
    }
}

fn restore_terminal(session: &mut Session) {
    for byte in b"stty icanon -echo\n" {
        session.bus.uart.push_rx(*byte);
    }

    let prompt = session.prompt.clone();
    repl::wait_for_prompt(&mut session.bus, &mut session.hart, &prompt);

    session.bus.uart.drain_tx();
    session.bus.uart_stderr.drain_tx();
    session.bus.uart_ctrl.drain_tx();
}

fn run_shell_slice(
    session: &mut Session,
    state: &mut repl::ExecState,
    slice_nanos: u64,
) -> repl::SliceOutcome {
    repl::run_slice(
        &mut session.bus,
        &mut session.hart,
        &session.prompt,
        session.is_shell,
        None,
        false,
        state,
        slice_nanos,
    )
}

fn finish_shell_exec(session: &mut Session, state: repl::ExecState, trim: bool) -> ExecutionResult {
    let was_terminal = state.is_terminal();
    let stderr_tail = repl::finish_stderr(&state);
    let stdout = repl::finish_output(&session.bus, None, false, state, trim);

    let mut timed_out = false;
    let exit_code = if session.is_shell {
        let ctrl_bytes = repl::drain_ctrl_with_grace(&mut session.bus, &mut session.hart);
        match ctrl_bytes.first() {
            Some(byte) => *byte as u32,
            None if session.hart.shutdown_requested => EXIT_POWERED_OFF,
            None => {
                timed_out = true;
                124
            }
        }
    } else if session.hart.shutdown_requested {
        EXIT_POWERED_OFF
    } else {
        0
    };

    let mut stderr = stderr_tail;
    stderr.push_str(&String::from_utf8_lossy(
        &session.bus.uart_stderr.drain_tx(),
    ));
    let mut stderr = if trim {
        stderr.trim_end().to_string()
    } else {
        stderr
    };

    if session.hart.shutdown_requested {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(POWERED_OFF_NOTE);
    } else if session.is_shell && timed_out {
        recover_shell(session);
    }

    if session.is_shell && was_terminal && timed_out && !session.shell_lost {
        restore_terminal(session);
    }

    ExecutionResult {
        stdout,
        stderr,
        exit_code,
    }
}

fn stage_long_command(session: &mut Session, code: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(code.as_bytes());
    let prompt = session.prompt.clone();

    for (i, chunk) in encoded.as_bytes().chunks(STAGE_CHUNK).enumerate() {
        let chunk = std::str::from_utf8(chunk).unwrap_or_default();
        let redirect = if i == 0 { ">" } else { ">>" };
        let upload = format!("printf %s {chunk} {redirect} {STAGE_PATH}.b64\n");

        for byte in upload.bytes() {
            session.bus.uart.push_rx(byte);
        }
        repl::wait_for_prompt(&mut session.bus, &mut session.hart, &prompt);
        session.bus.uart.drain_tx();
        session.bus.uart_stderr.drain_tx();
        session.bus.uart_ctrl.drain_tx();
    }

    format!(
        "base64 -d {STAGE_PATH}.b64 > {STAGE_PATH}.sh && rm -f {STAGE_PATH}.b64; \
         sh {STAGE_PATH}.sh"
    )
}

fn stage_stdin(session: &mut Session, data: &[u8]) {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let prompt = session.prompt.clone();

    for (i, chunk) in encoded.as_bytes().chunks(STDIN_STAGE_CHUNK).enumerate() {
        let chunk = std::str::from_utf8(chunk).unwrap_or_default();
        let redirect = if i == 0 { ">" } else { ">>" };
        let upload = format!("printf %s {chunk} {redirect} {STDIN_PATH}.b64\n");

        for byte in upload.bytes() {
            session.bus.uart.push_rx(byte);
        }
        repl::wait_for_prompt(&mut session.bus, &mut session.hart, &prompt);
        session.bus.uart.drain_tx();
        session.bus.uart_stderr.drain_tx();
        session.bus.uart_ctrl.drain_tx();
    }

    let decode = format!("base64 -d {STDIN_PATH}.b64 > {STDIN_PATH} && rm -f {STDIN_PATH}.b64\n");
    for byte in decode.bytes() {
        session.bus.uart.push_rx(byte);
    }
    repl::wait_for_prompt(&mut session.bus, &mut session.hart, &prompt);
    session.bus.uart.drain_tx();
    session.bus.uart_stderr.drain_tx();
    session.bus.uart_ctrl.drain_tx();
}

fn stage_pyrunner_code(session: &mut Session, encoded: &str) -> String {
    for (i, chunk) in encoded.as_bytes().chunks(PYRUNNER_STAGE_CHUNK).enumerate() {
        let chunk = std::str::from_utf8(chunk).unwrap_or_default();
        let mode = if i == 0 { "w" } else { "a" };
        let statement = format!("open('{STAGE_PATH}.py.b64','{mode}').write('{chunk}')");
        let line = base64::engine::general_purpose::STANDARD.encode(statement.as_bytes());

        for byte in line.bytes() {
            session.bus.uart_data.push_rx(byte);
        }
        session.bus.uart_data.push_rx(b'\n');

        repl::capture_output(
            &mut session.bus,
            &mut session.hart,
            b"",
            30,
            false,
            Some(PYRUNNER_SENTINEL),
            true,
        );
        session.bus.uart_ctrl.drain_tx();
        session.bus.uart_data.drain_tx();
    }

    let loader = format!(
        "import base64 as _vb, os as _vo\n\
         _vs = _vb.b64decode(open('{STAGE_PATH}.py.b64').read())\n\
         _vo.remove('{STAGE_PATH}.py.b64')\n\
         exec(compile(_vs, '<vpod>', 'exec'))"
    );
    base64::engine::general_purpose::STANDARD.encode(loader.as_bytes())
}

fn install_prompt_sentinel(bus: &mut MachineBus, hart: &mut Hart, prompt_bytes: &mut Vec<u8>) {
    if prompt_bytes == SHELL_PROMPT_SENTINEL {
        return;
    }

    let export = "set -o ignoreeof; export PS2=''; \
         export PS1='$(__ec $?)'\"$(printf '\\037vpod\\037')\"; export -n PS1\n";
    for byte in export.bytes() {
        bus.uart.push_rx(byte);
    }

    repl::wait_for_prompt(bus, hart, SHELL_PROMPT_SENTINEL);
    bus.uart.drain_tx();
    bus.uart_stderr.drain_tx();
    bus.uart_ctrl.drain_tx();
    *prompt_bytes = SHELL_PROMPT_SENTINEL.to_vec();
}

struct CachedBase {
    path: String,
    base: machine::cow_ram::CowRam,
    tail: Vec<u8>,
    flags: u8,
}

pub struct SessionManager {
    sessions: RefCell<HashMap<u64, Session>>,
    next_id: Cell<u64>,
    base_cache: RefCell<Option<CachedBase>>,
}

unsafe impl Sync for SessionManager {}

pub static SESSION_MANAGER: LazyLock<SessionManager> = LazyLock::new(|| SessionManager {
    sessions: RefCell::new(HashMap::new()),
    next_id: Cell::new(1),
    base_cache: RefCell::new(None),
});

impl SessionManager {
    fn ensure_base(&self, snapshot_path: &str) -> Result<(), String> {
        let cache = self.base_cache.borrow();
        let hit = matches!(&*cache, Some(c) if c.path == snapshot_path);
        drop(cache);

        if !hit {
            let (base, tail, flags) = vm::_read_base_and_tail(snapshot_path.as_ref())?;
            *self.base_cache.borrow_mut() = Some(CachedBase {
                path: snapshot_path.to_string(),
                base,
                tail,
                flags,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_session(
        &self,
        snapshot_path: String,
        command: String,
        prompt: String,
        mount_args: Vec<vm::MountArg>,
        env: Vec<(String, String)>,
        secrets: Vec<SecretBinding>,
        network_policy: NetworkPolicy,
    ) -> Result<u64, String> {
        self.ensure_base(&snapshot_path)?;

        let cache = self.base_cache.borrow();
        let cached = cache.as_ref().unwrap();
        let flags = cached.flags;
        let ram_size = cached.base.ram_size();

        let (mut bus, mut hart) = vm::_bus_from_base(
            &cached.base,
            ram_size,
            &mount_args,
            true,
            secrets,
            network_policy,
        );

        machine::snapshot::restore_devices(
            &mut bus,
            &mut hart,
            &mut std::io::Cursor::new(&cached.tail),
        )
        .map_err(|e| format!("failed to restore devices: {e}"))?;
        drop(cache);

        let is_shell = command == "/bin/sh" || command == "sh" || command == "/bin/ash";
        let is_python = command == "python3" || command == "/usr/bin/python3";
        let shell_ready = flags & machine::snapshot::FLAG_SHELL_READY != 0;
        let python_ready = flags & machine::snapshot::FLAG_PYTHON_READY != 0;
        let use_pyrunner = is_python && python_ready;

        let mut prompt_bytes = if use_pyrunner {
            b"# ".to_vec()
        } else {
            prompt.into_bytes()
        };

        if is_shell {
            if !shell_ready {
                for byte in command.bytes() {
                    bus.uart.push_rx(byte);
                }

                bus.uart.push_rx(b'\n');
                repl::wait_for_prompt(&mut bus, &mut hart, &prompt_bytes);

                bus.uart.drain_tx();
                repl::shell_init(&mut bus, &mut hart, &prompt_bytes);
            } else {
                repl::sync_clock_and_reseed(&mut bus, &mut hart, &prompt_bytes);
            }
        } else if use_pyrunner {
            if !shell_ready {
                repl::wait_for_prompt(&mut bus, &mut hart, &prompt_bytes);
                bus.uart.drain_tx();
            }

            repl::shell_init(&mut bus, &mut hart, &prompt_bytes);
        } else {
            repl::reseed(&mut bus, &mut hart, &prompt_bytes);

            let launch = format!("stty -echo; {command}\n");
            for byte in launch.bytes() {
                bus.uart.push_rx(byte);
            }

            repl::wait_for_prompt(&mut bus, &mut hart, &prompt_bytes);

            bus.uart.drain_tx();
            bus.uart_stderr.drain_tx();
            bus.uart_ctrl.drain_tx();
        }

        if !mount_args.is_empty() && (is_shell || use_pyrunner) {
            let mut script = String::new();
            for (i, m) in mount_args.iter().enumerate() {
                script.push_str(&format!(
                    "mkdir -p {0} && mount -t virtiofs vfs{1} {0} 2>/dev/null; ",
                    m.guest_path, i
                ));
            }

            script.push('\n');
            for byte in script.bytes() {
                bus.uart.push_rx(byte);
            }

            repl::wait_for_prompt(&mut bus, &mut hart, &prompt_bytes);
            bus.uart.drain_tx();
        }

        if !env.is_empty() {
            if is_shell || use_pyrunner {
                apply_env_to_shell(&mut bus, &mut hart, &prompt_bytes, &env);
            }

            if python_ready {
                apply_env_to_pyrunner(&mut bus, &mut hart, &env);
            }
        }

        if is_shell {
            install_prompt_sentinel(&mut bus, &mut hart, &mut prompt_bytes);
        }

        warn_if_aot_mismatch(&hart);

        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.sessions.borrow_mut().insert(
            id,
            Session {
                bus,
                hart,
                prompt: prompt_bytes,
                is_shell,
                is_pyrunner: use_pyrunner,
                has_pyrunner: python_ready,
                pyrunner_dirty: false,
                pyrunner_reseeded: false,
                shell_lost: false,
                exec: None,
                staged_stdin: Vec::new(),
                env,
            },
        );

        Ok(id)
    }

    pub fn exec_code(
        &self,
        handle: u64,
        code: String,
        timeout: Option<u64>,
    ) -> Result<ExecutionResult, String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        if session.hart.shutdown_requested {
            return Err(POWERED_OFF_MESSAGE.to_string());
        }

        if session.shell_lost {
            return Err(SHELL_LOST_MESSAGE.to_string());
        }

        session.bus.uart.drain_tx();
        session.bus.uart_stderr.drain_tx();
        session.bus.uart_ctrl.drain_tx();
        session.bus.uart_data.drain_tx();

        let use_pyrunner = if code.starts_with('\0') {
            session.has_pyrunner
        } else {
            session.is_pyrunner
        };

        let code = if let Some(s) = code.strip_prefix('\0') {
            s.to_string()
        } else {
            code
        };

        if use_pyrunner {
            if session.pyrunner_dirty {
                restart_pyrunner(session);
                session.pyrunner_dirty = false;

                if !session.env.is_empty() {
                    let env = session.env.clone();
                    apply_env_to_pyrunner(&mut session.bus, &mut session.hart, &env);
                }
            }

            if !session.pyrunner_reseeded {
                reseed_pyrunner(session);
                session.pyrunner_reseeded = true;
            }

            let b64 = base64::engine::general_purpose::STANDARD.encode(code.as_bytes());
            let b64 = if b64.len() > PYRUNNER_MAX_LINE {
                stage_pyrunner_code(session, &b64)
            } else {
                b64
            };

            for byte in b64.bytes() {
                session.bus.uart_data.push_rx(byte);
            }
            session.bus.uart_data.push_rx(b'\n');

            let stdout = repl::capture_output(
                &mut session.bus,
                &mut session.hart,
                b"",
                timeout.unwrap_or(120),
                false,
                Some(PYRUNNER_SENTINEL),
                true,
            );

            let ctrl_bytes = repl::drain_ctrl_with_grace(&mut session.bus, &mut session.hart);
            let exit_code = match ctrl_bytes.first() {
                Some(byte) => *byte as u32,
                None if session.hart.shutdown_requested => EXIT_POWERED_OFF,
                None => {
                    session.pyrunner_dirty = true;
                    124
                }
            };

            let stderr_bytes = session.bus.uart_stderr.drain_tx();
            let mut stderr = String::from_utf8_lossy(&stderr_bytes)
                .trim_end()
                .to_string();

            if session.hart.shutdown_requested {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }

                stderr.push_str(POWERED_OFF_NOTE);
            }

            Ok(ExecutionResult {
                stdout,
                stderr,
                exit_code,
            })
        } else {
            begin_shell_exec(session, code, timeout.unwrap_or(30), ExecMode::Closed);

            let mut state = session
                .exec
                .take()
                .unwrap_or_else(|| repl::ExecState::new(30));
            while run_shell_slice(session, &mut state, u64::MAX) == repl::SliceOutcome::Yielded {}

            Ok(finish_shell_exec(session, state, true))
        }
    }

    pub fn exec_slice(
        &self,
        handle: u64,
        code: Option<String>,
        timeout: Option<u64>,
        slice_nanos: u64,
        mode: ExecMode,
    ) -> Result<SliceOutput, String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        if session.hart.shutdown_requested {
            return Err(POWERED_OFF_MESSAGE.to_string());
        }

        if session.shell_lost {
            return Err(SHELL_LOST_MESSAGE.to_string());
        }

        if let Some(code) = code {
            if session.is_pyrunner || code.starts_with('\0') {
                return Err("slicing is not supported for code.run()".to_string());
            }

            session.bus.uart.drain_tx();
            session.bus.uart_stderr.drain_tx();
            session.bus.uart_ctrl.drain_tx();
            session.bus.uart_data.drain_tx();

            begin_shell_exec(session, code, timeout.unwrap_or(30), mode);
        }

        let mut state = match session.exec.take() {
            Some(state) => state,
            None => return Err("no command is running in this session".to_string()),
        };

        let outcome = run_shell_slice(session, &mut state, slice_nanos);
        state.absorb_stderr(&session.bus.uart_stderr.drain_tx());

        if outcome == repl::SliceOutcome::Yielded {
            let prompt = session.prompt.clone();
            let stdout = repl::drain_output(&mut state, &prompt);
            let stderr = repl::drain_stderr(&mut state);
            session.exec = Some(state);

            return Ok(SliceOutput {
                stdout,
                stderr,
                exit_code: None,
            });
        }

        let finished = finish_shell_exec(session, state, false);

        Ok(SliceOutput {
            stdout: finished.stdout,
            stderr: finished.stderr,
            exit_code: Some(finished.exit_code),
        })
    }

    pub fn write_stdin(&self, handle: u64, data: Vec<u8>) -> Result<(), String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        if session.exec.is_none() {
            session.staged_stdin.extend_from_slice(&data);
            return Ok(());
        }

        for byte in data {
            session.bus.uart.push_rx(byte);
        }

        Ok(())
    }

    pub fn interrupt_session(&self, handle: u64) -> Result<(), String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        if session.exec.is_none() {
            return Ok(());
        }

        session.bus.uart.push_rx(0x03);
        Ok(())
    }

    pub fn close_session(&self, handle: u64) {
        self.sessions.borrow_mut().remove(&handle);
    }

    pub fn suspend_session(&self, handle: u64) -> Result<Vec<u8>, String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        if session.pyrunner_dirty {
            restart_pyrunner(session);
            session.pyrunner_dirty = false;
        }

        let mut buf = Vec::new();
        machine::snapshot::save_delta(&session.bus, &session.hart, &mut buf)
            .map_err(|e| format!("suspend failed: {e}"))?;

        let meta = format!(
            "{}|{}|{}|{}",
            if session.is_shell {
                "shell"
            } else if session.is_pyrunner {
                "pyrunner"
            } else {
                "custom"
            },
            session.has_pyrunner,
            session.pyrunner_reseeded,
            String::from_utf8_lossy(&session.prompt),
        );

        let meta_bytes = meta.as_bytes();
        buf.extend_from_slice(meta_bytes);
        buf.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());

        Ok(buf)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resume_session(
        &self,
        snapshot_path: String,
        delta: Vec<u8>,
        _command: String,
        _prompt: String,
        mount_args: Vec<vm::MountArg>,
        env: Vec<(String, String)>,
        secrets: Vec<SecretBinding>,
        network_policy: NetworkPolicy,
    ) -> Result<u64, String> {
        self.ensure_base(&snapshot_path)?;

        let cache = self.base_cache.borrow();
        let cached = cache.as_ref().unwrap();
        let ram_size = cached.base.ram_size();
        let (mut bus, mut hart) = vm::_bus_from_base(
            &cached.base,
            ram_size,
            &mount_args,
            true,
            secrets,
            network_policy,
        );
        drop(cache);

        let meta_len_offset = delta.len() - 4;
        let meta_len = u32::from_le_bytes(delta[meta_len_offset..].try_into().unwrap()) as usize;
        let meta_offset = meta_len_offset - meta_len;
        let meta_str = String::from_utf8_lossy(&delta[meta_offset..meta_len_offset]).to_string();
        let delta_bytes = &delta[..meta_offset];

        let mut cursor = std::io::Cursor::new(delta_bytes);
        machine::snapshot::restore_delta(&mut bus, &mut hart, &mut cursor)
            .map_err(|e| format!("resume failed: {e}"))?;

        let parts: Vec<&str> = meta_str.splitn(4, '|').collect();
        let prompt_bytes: Vec<u8> = if parts.len() == 4 {
            parts[3].as_bytes().to_vec()
        } else {
            b"# ".to_vec()
        };

        bus.uart.drain_tx();
        bus.uart_stderr.drain_tx();
        bus.uart_ctrl.drain_tx();
        hart.is_waiting = false;
        repl::sync_clock(&mut bus, &mut hart, &prompt_bytes);
        let (is_shell, is_pyrunner, has_pyrunner, pyrunner_reseeded, mut prompt) =
            if parts.len() == 4 {
                let kind = parts[0];
                let has_py = parts[1] == "true";
                let reseeded = parts[2] == "true";
                let prompt = parts[3].as_bytes().to_vec();
                (
                    kind == "shell",
                    kind == "pyrunner",
                    has_py,
                    reseeded,
                    prompt,
                )
            } else {
                (true, false, false, false, b"# ".to_vec())
            };

        if !env.is_empty() {
            apply_env_to_shell(&mut bus, &mut hart, &prompt, &env);

            if has_pyrunner {
                apply_env_to_pyrunner(&mut bus, &mut hart, &env);
            }
        }

        if is_shell {
            install_prompt_sentinel(&mut bus, &mut hart, &mut prompt);
        }

        warn_if_aot_mismatch(&hart);

        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.sessions.borrow_mut().insert(
            id,
            Session {
                bus,
                hart,
                prompt,
                is_shell,
                is_pyrunner,
                has_pyrunner,
                pyrunner_dirty: false,
                pyrunner_reseeded,
                shell_lost: false,
                exec: None,
                staged_stdin: Vec::new(),
                env,
            },
        );

        Ok(id)
    }

    pub fn trace_start(&self, handle: u64, options: WitTraceOptions) -> Result<(), String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        session.bus.start_trace(TraceOptions {
            processes: options.processes,
            files: options.files,
            network: options.network,
            mounts: options.mounts,
            buffer_bytes: if options.buffer_bytes == 0 {
                DEFAULT_BUFFER_BYTES
            } else {
                options.buffer_bytes as usize
            },
        });

        if session.bus.traces_syscalls() {
            session.bus.set_trace_quiet(true);
            prepare_tracing(session);
            session.bus.set_trace_quiet(false);
        }

        Ok(())
    }

    pub fn trace_drain(&self, handle: u64, max_bytes: u32) -> Result<String, String> {
        let sessions = self.sessions.borrow();
        let session = sessions
            .get(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        let tracer = session
            .bus
            .tracer()
            .ok_or_else(|| "tracing is not enabled for this session".to_string())?;

        Ok(tracer.drain_text(max_bytes as usize))
    }

    pub fn trace_stop(&self, handle: u64) -> Result<(), String> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(&handle)
            .ok_or_else(|| format!("invalid session handle: {handle}"))?;

        session.bus.stop_trace();
        Ok(())
    }
}

const PYRUNNER_RESEED_CODE: &str = "\
import sys, random
random.seed()
numpy = sys.modules.get('numpy')
if numpy is not None:
    numpy.random.seed()
del sys, random, numpy";

fn warn_if_pyrunner_unseeded(complaint: &[u8]) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    if complaint.is_empty() || WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }

    eprintln!(
        "[vpod] warning: could not reseed the interpreter's random module, so every \
         sandbox from this snapshot will get the same random.random() sequence. \
         os.urandom, secrets and uuid4 are unaffected. ({})",
        String::from_utf8_lossy(complaint).trim()
    );
}

fn reseed_pyrunner(session: &mut Session) {
    let line = base64::engine::general_purpose::STANDARD.encode(PYRUNNER_RESEED_CODE.as_bytes());

    for byte in line.bytes() {
        session.bus.uart_data.push_rx(byte);
    }
    session.bus.uart_data.push_rx(b'\n');

    let _ = repl::capture_output(
        &mut session.bus,
        &mut session.hart,
        b"",
        30,
        false,
        Some(PYRUNNER_SENTINEL),
        true,
    );

    repl::drain_ctrl_with_grace(&mut session.bus, &mut session.hart);
    warn_if_pyrunner_unseeded(&session.bus.uart_stderr.drain_tx());

    session.bus.uart_data.drain_tx();
}

fn restart_pyrunner(session: &mut Session) {
    let restart = b"pkill -9 -f pyrunner.py; PYR=/usr/bin/python3.real; [ -x $PYR ] || PYR=python3; $PYR /usr/lib/vpod/pyrunner.py &\n";
    for byte in restart {
        session.bus.uart.push_rx(*byte);
    }

    repl::wait_for_prompt(&mut session.bus, &mut session.hart, &session.prompt);

    session.bus.uart.drain_tx();
    session.bus.uart_stderr.drain_tx();
    session.bus.uart_ctrl.drain_tx();
    session.bus.uart_data.drain_tx();

    repl::settle(&mut session.bus, &mut session.hart, 2_000_000_000);
    session.bus.uart_data.drain_tx();

    let probe = base64::engine::general_purpose::STANDARD.encode(b"pass");
    for byte in probe.bytes() {
        session.bus.uart_data.push_rx(byte);
    }
    session.bus.uart_data.push_rx(b'\n');

    let _ = repl::capture_output(
        &mut session.bus,
        &mut session.hart,
        b"",
        10,
        false,
        Some(PYRUNNER_SENTINEL),
        true,
    );

    session.bus.uart_data.drain_tx();
    session.bus.uart_stderr.drain_tx();
    session.bus.uart_ctrl.drain_tx();

    session.pyrunner_reseeded = true;
}

#[cfg(test)]
mod env_tests {
    use super::{ENV_VALUE_CHUNK, MAX_INLINE_EXEC, env_statements, shell_quote};

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_quote_is_closed_escaped_and_reopened() {
        assert_eq!(shell_quote("a'b"), r#"'a'\''b'"#);
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn a_plain_value_becomes_one_quoted_assignment() {
        assert_eq!(
            env_statements(&pairs(&[("TZ", "UTC")])),
            vec!["export TZ='UTC'"]
        );
    }

    fn value_a_shell_sees(name: &str, value: &str) -> String {
        let script = format!(
            "{}\nprintf %s \"${}\"",
            env_statements(&pairs(&[(name, value)])).join("\n"),
            name
        );

        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("could not run /bin/sh");

        assert!(
            output.status.success(),
            "the shell rejected the export: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn a_value_carrying_shell_syntax_arrives_literally() {
        for hostile in [
            "'; rm -rf /; echo '",
            "$HOME",
            "`id`",
            "$(id)",
            "a'b",
            "''",
            "\\",
            "line one\nline two",
            "trailing space ",
            "* ? [a-z]",
        ] {
            assert_eq!(
                value_a_shell_sees("K", hostile),
                hostile,
                "the shell did not see {hostile:?} literally"
            );
        }
    }

    #[test]
    fn a_long_value_survives_being_appended_in_pieces() {
        let value: String = std::iter::repeat_n("abc'def", 400).collect();

        assert_eq!(value_a_shell_sees("BIG", &value), value);
    }

    #[test]
    fn every_quote_in_a_value_is_escaped() {
        let statements = env_statements(&pairs(&[("K", "a'b'c")]));
        let assignment = &statements[0];

        assert_eq!(assignment, r#"export K='a'\''b'\''c'"#);
        assert_eq!(
            assignment.matches(r"'\''").count(),
            2,
            "one escape per quote in the value"
        );
    }

    #[test]
    fn a_dollar_sign_is_not_expanded() {
        assert_eq!(
            env_statements(&pairs(&[("K", "$HOME `id` $(id)")])),
            vec!["export K='$HOME `id` $(id)'"]
        );
    }

    #[test]
    fn a_long_value_is_appended_across_statements_that_each_fit() {
        let value = "x".repeat(ENV_VALUE_CHUNK * 3 + 7);
        let statements = env_statements(&pairs(&[("BIG", &value)]));

        assert_eq!(statements.len(), 4, "one assignment plus three appends");
        assert!(statements[0].starts_with("export BIG='"));
        assert!(statements[1].starts_with(r#"BIG="$BIG"'"#));

        for statement in &statements {
            assert!(
                statement.len() < MAX_INLINE_EXEC,
                "a statement outran the shell's input limit at {} bytes",
                statement.len()
            );
        }
    }

    #[test]
    fn a_long_value_of_nothing_but_quotes_still_fits() {
        let value = "'".repeat(ENV_VALUE_CHUNK);
        let statements = env_statements(&pairs(&[("Q", &value)]));

        for statement in &statements {
            assert!(
                statement.len() < MAX_INLINE_EXEC,
                "escaping pushed a statement to {} bytes",
                statement.len()
            );
        }
    }

    #[test]
    fn an_empty_value_is_still_exported() {
        assert_eq!(env_statements(&pairs(&[("K", "")])), vec!["export K=''"]);
    }

    #[test]
    fn variables_keep_the_order_they_were_given() {
        let statements = env_statements(&pairs(&[("A", "1"), ("B", "2")]));

        assert_eq!(statements, vec!["export A='1'", "export B='2'"]);
    }
}
