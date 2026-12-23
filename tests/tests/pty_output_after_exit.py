import subprocess

name = "pty-output"


def beamctl_with_tty(command):
    # Use su --pty to set a controlling tty for beamctl
    return subprocess.run(
        ["su", "--pty", "root", "-c", f"beamctl {command}"],
        stdout=subprocess.PIPE,
        timeout=10,
    ).stdout


def wait_for_exit():
    subprocess.check_call(["beamctl", "wait", name, "--state", "exited", "--timeout", "5"])


# Without a controlling tty beamctl starts the service, but fails to attach to it.
script = "sleep 1; echo run >> /tmp/runs; echo output of run $(wc -l < /tmp/runs)"
result = subprocess.run(["beamctl", "start", "--name", name, "--pty", "--", "sh", "-c", script])
assert result.returncode == 1, result

# The first attach after the service exited shows what it wrote.
wait_for_exit()
output = beamctl_with_tty(f"attach {name}")
assert b"output of run 1\r\n" in output, output
assert output.endswith(b"(exited normally)\r\n"), output

# There is nothing left to read for the next one.
output = beamctl_with_tty(f"attach {name}")
assert output == f"could not attach to {name} (exited normally)\r\n".encode(), output

# Every start gets a new pty, without the unread output of the previous run.
for _ in range(2):
    subprocess.check_call(["beamctl", "restart", name])
    wait_for_exit()
output = beamctl_with_tty(f"attach {name}")
assert b"output of run 2" not in output, output
assert b"output of run 3\r\n" in output, output

# A command that finishes right away does not lose its output either.
for _ in range(20):
    output = beamctl_with_tty("start --pty echo hello")
    assert b"hello\r\n" in output, output
