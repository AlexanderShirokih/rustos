//! Утилиты запуска внешних команд проверяют код возврата, а имя команды включают в сообщение
//! об отказе.
//!
//! `run_streaming` отдаёт код возврата вызывающему, а наблюдатель вывода может остановить
//! команду раньше её выхода. У прогонов testrunner и под санитайзером маркеры вывода и код
//! разбираются вместе.

use std::{
    io::{BufRead, BufReader, Read},
    ops::ControlFlow,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
};

use anyhow::{Context, Result, bail};

pub(crate) enum Streamed {
    Exited(ExitStatus),
    Stopped,
}

pub(crate) fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("Failed to run {what}"))?;
    if !status.success() {
        bail!("{what} failed with {status}");
    }
    Ok(())
}

pub(crate) fn output(cmd: &mut Command, what: &str) -> Result<String> {
    let output = cmd
        .output()
        .with_context(|| format!("Failed to run {what}"))?;
    if !output.status.success() {
        bail!("{what} failed with {}", output.status);
    }
    String::from_utf8(output.stdout).with_context(|| format!("{what} returned non-UTF-8 output"))
}

pub(crate) fn run_streaming(
    cmd: &mut Command,
    what: &str,
    mut observe: impl FnMut(&str) -> ControlFlow<()>,
) -> Result<Streamed> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("Failed to launch {what}"))?;
    let stdout = child
        .stdout
        .take()
        .with_context(|| format!("{what} stdout not captured"))?;

    match stream_lines(stdout, what, &mut observe) {
        Ok(ControlFlow::Continue(())) => child
            .wait()
            .map(Streamed::Exited)
            .with_context(|| format!("Failed to wait for {what}")),
        Ok(ControlFlow::Break(())) => {
            terminate(&mut child, what)?;

            Ok(Streamed::Stopped)
        }
        Err(error) => {
            // Отказ остановки не заменяет исходную ошибку чтения.
            let _ = terminate(&mut child, what);

            Err(error)
        }
    }
}

pub(crate) fn execute_commands(commands: &[String], cwd: &Path) -> Result<()> {
    for command in commands {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]).current_dir(cwd);
        run(&mut cmd, command)?;
    }
    Ok(())
}

fn stream_lines(
    stdout: impl Read,
    what: &str,
    observe: &mut impl FnMut(&str) -> ControlFlow<()>,
) -> Result<ControlFlow<()>> {
    let mut reader = BufReader::new(stdout);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = reader
            .read_until(b'\n', &mut bytes)
            .with_context(|| format!("Failed to read {what} output"))?;
        if read == 0 {
            return Ok(ControlFlow::Continue(()));
        }

        // Вывод порта UART содержит байты вне UTF-8 и оканчивает строку `\r\n`.
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim_end_matches(['\n', '\r']);
        println!("{line}");
        if observe(line).is_break() {
            return Ok(ControlFlow::Break(()));
        }
    }
}

fn terminate(child: &mut Child, what: &str) -> Result<()> {
    // `timeout` в роли команды передаёт SIGTERM своим потомкам, а SIGKILL останавливает только
    // `timeout`.
    run(Command::new("kill").arg(child.id().to_string()), "kill")?;
    child
        .wait()
        .with_context(|| format!("Failed to wait for {what}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, ops::ControlFlow, time::Instant};

    use super::*;

    #[test]
    fn a_stopped_command_takes_its_descendants_down() {
        let pid_file = std::env::temp_dir().join(format!("xtask-stream-{}", std::process::id()));
        let script = format!("echo $$ > {}; echo DONE; exec sleep 30", pid_file.display());
        let mut command = Command::new("timeout");
        command.args(["30", "sh", "-c", &script]);
        let started = Instant::now();

        let streamed = run_streaming(&mut command, "sleeper", |line| {
            if line == "DONE" {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();

        assert!(matches!(streamed, Streamed::Stopped));
        assert!(started.elapsed().as_secs() < 10);
        let sleeper = fs::read_to_string(&pid_file).unwrap();
        fs::remove_file(&pid_file).unwrap();
        let alive = Command::new("kill")
            .args(["-0", sleeper.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!alive.success(), "the sleeper outlived the stop");
    }

    #[test]
    fn invalid_bytes_and_carriage_returns_do_not_break_lines() {
        let mut command = Command::new("printf");
        command.arg(r"a\377b\r\n[TEST-DONE: 1]\n");
        let mut lines = Vec::new();

        let streamed = run_streaming(&mut command, "printf", |line| {
            lines.push(line.to_owned());
            ControlFlow::Continue(())
        })
        .unwrap();

        assert!(matches!(streamed, Streamed::Exited(status) if status.success()));
        assert_eq!(lines, ["a\u{FFFD}b", "[TEST-DONE: 1]"]);
    }
}
