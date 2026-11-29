"""Opt-in registration helpers for commands and Jupyter notebook cells."""
import subprocess
import uuid


def execution_id():
    """Call once per execution of an opted-in cell."""
    return uuid.uuid4().hex


def register(direction, path, *, cell=None):
    """Register a closed output or opened input using a root-relative path.

    For a notebook supply (saved notebook path, BLAKE3 digest, cell ID,
    execution ID). The enclosing devatlas run must opt in to notebook evidence.
    """
    args = ["devatlas", "artifact", "register", direction, str(path)]
    if cell is not None:
        args.extend(cell)
    return subprocess.check_output(args, text=True, timeout=120).strip()
