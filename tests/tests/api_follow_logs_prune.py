import subprocess

def follow_logs(name):
    return subprocess.Popen(["beamctl", "logs", "--follow", name], stdout=subprocess.PIPE)

# Pruning a running service ends `logs --follow`.
subprocess.check_call(["beamctl", "start", "--name", "running", "--", "sh", "-c", "echo bar; exec sleep 100"])
follower = follow_logs("running")
assert follower.stdout.readline() == b"bar\n"

subprocess.check_call(["beamctl", "stop", "running", "--prune"])
follower.communicate(timeout=10)
assert follower.returncode == 0, follower.returncode

# Pruning a service that already exited ends `logs --follow` too.
subprocess.check_call(["beamctl", "start", "--name", "exited", "--", "echo", "bar"])
follower = follow_logs("exited")
assert follower.stdout.readline() == b"bar\n"
assert follower.stdout.readline() == b"[log stream closed]\n"

# A plain stop keeps the service, so the follower keeps waiting.
subprocess.check_call(["beamctl", "stop", "exited"])
try:
    follower.wait(timeout=1)
    assert False, "follower exited before the service was pruned"
except subprocess.TimeoutExpired:
    pass

subprocess.check_call(["beamctl", "stop", "exited", "--prune"])
output, _ = follower.communicate(timeout=10)
assert output == b"", output
assert follower.returncode == 0, follower.returncode
