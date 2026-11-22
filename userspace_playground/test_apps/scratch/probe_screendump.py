import subprocess, time, os, sys
from PIL import Image
SOCK="/tmp/dragos-qmp.sock"
def hmp(cmd):
    s=subprocess.run(["socat","-t","2","-","UNIX-CONNECT:"+SOCK],
        input=(cmd+"\n").encode(), capture_output=True)
    return s.stdout.decode(errors="replace")
print(hmp("screendump /tmp/opencode/sd.ppm")[:200])
