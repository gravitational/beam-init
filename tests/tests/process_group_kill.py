import os
import psutil
import subprocess
import time

def process_exists_non_zombie(process_name):
    psutil.process_iter.cache_clear()
    for proc in psutil.process_iter(['pid', 'ppid', 'name', 'status']):
        info = proc.info
        print(f"{info["pid"]:<2} {info["ppid"]:<2} {info["name"]:<10} {info["status"]}")
        if info["name"] == process_name and info["status"] != "zombie":
            return True

    return False

subprocess.check_call(["beamctl", "start", "--name", "sleep", "--", "sh", "-c", "sleep 10"])

# Wait a bit to ensure the service has started
time.sleep(.1)

assert process_exists_non_zombie("sleep"), "Sleep not started"

subprocess.check_call(["beamctl", "stop", "sleep"])

assert not process_exists_non_zombie("sleep"), "Sleep still up"
