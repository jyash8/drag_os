import urllib.request
import re

url = "https://gitlab.freedesktop.org/virgl/virglrenderer/-/raw/main/src/vrend_renderer.c"
try:
    req = urllib.request.Request(url, headers={'User-Agent': 'Mozilla/5.0'})
    with urllib.request.urlopen(req, timeout=10) as resp:
        content = resp.read().decode('utf-8', errors='ignore')
    print("Downloaded vrend_renderer.c, length:", len(content))
    with open("scratch/vrend_renderer.c", "w") as f:
        f.write(content)
except Exception as e:
    print("Failed to download:", e)
