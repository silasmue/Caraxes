# SPDX-License-Identifier: MIT
# gofile.py <file> <script> [args]: the script; the file appears when its measured part begins (its meet())
import os, runpy, sys
import meet
go, sys.argv = sys.argv[1], sys.argv[2:]
sys.path.insert(0, os.path.dirname(os.path.abspath(sys.argv[0])))
meet.meet = lambda: open(go, "w").close()
runpy.run_path(sys.argv[0], run_name="__main__")
