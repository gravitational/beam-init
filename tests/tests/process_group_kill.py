import os
import subprocess
import time

from common import process_exists_non_zombie

subprocess.check_call(["beamctl", "start", "--name", "sleep", "--", "sh", "-c", "sleep 10"])

# Wait a bit to ensure the service has started
time.sleep(.1)

assert process_exists_non_zombie("sleep"), "Sleep not started"

subprocess.check_call(["beamctl", "stop", "sleep"])

assert not process_exists_non_zombie("sleep"), "Sleep still up"
