#!/bin/bash
export LD_PRELOAD="/home/jyash8/Projects/drag_os/scratch/libtrace_creates.so /home/jyash8/Projects/drag_os/scratch/libtrace_virgl.so"
python3 /home/jyash8/Projects/drag_os/scratch/verify_headless_graphics.py > /tmp/trace_virgl_out.log 2>&1
