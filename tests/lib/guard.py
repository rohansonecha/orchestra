"""tests/lib/guard.py: Python tests write a fake ~/.orchestra, so they run
only in the private world that tests/lib/tmux-isolation.sh makes."""
import os, pwd, sys


def require_test_world(script):
    """Exit unless this is a test with its own tmux server and HOME."""
    if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
        sys.exit(f"run it through {script} (needs a private tmux server)")
    home, real = os.environ.get("HOME", ""), pwd.getpwuid(os.geteuid()).pw_dir
    if not home or os.path.realpath(home) == os.path.realpath(real):
        sys.exit(f"run it through {script} (needs a temp HOME)")
