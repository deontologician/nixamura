"""Test launcher for Type=forking: leave the one-request service running in
the background the way a traditional daemon does, and exit."""
import os
import runpy
import sys

if os.fork():
    os._exit(0)
os.setsid()
if os.fork():
    os._exit(0)
runpy.run_path(sys.argv[1], run_name="__main__")
