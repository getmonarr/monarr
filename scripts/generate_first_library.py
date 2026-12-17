"""Create the disposable videos for verify_first_library.py in a new directory."""

from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1])
root.mkdir(mode=0o700)
for key, size, color, tone in [
    ("e1", "1920x1080", "red", 440),
    ("e2", "1920x1080", "blue", 500),
    ("hd", "1920x1080", "green", 200),
    ("uhd", "3840x2160", "orange", 650),
    ("better", "1920x1080", "purple", 900),
    ("late", "1280x720", "white", 150),
]:
    dest = root / (key + ".mkv")
    subprocess.run([
        "ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
        f"color=c={color}:s={size}:r=4:d=1", "-f", "lavfi", "-i",
        f"sine=frequency={tone}:sample_rate=48000:duration=1",
        "-c:v", "libx264", "-threads", "2", "-preset", "ultrafast",
        "-pix_fmt", "yuv420p", "-c:a", "aac", str(dest),
    ], check=True)
    subprocess.run([
        "ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "2",
        "-i", str(dest), "-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-",
    ], check=True)
