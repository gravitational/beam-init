import psutil

def process_exists_non_zombie(process_name):
    psutil.process_iter.cache_clear()
    for proc in psutil.process_iter(['pid', 'ppid', 'name', 'status']):
        info = proc.info
        print(f"{info["pid"]:<2} {info["ppid"]:<2} {info["name"]:<10} {info["status"]}")
        if info["name"] == process_name and info["status"] != "zombie":
            return True

    return False
