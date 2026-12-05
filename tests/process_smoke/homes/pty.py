"""Run a fixture command in a disposable PTY and respond to expected prompts."""

from collections import deque
import errno
import json
import os
import pty
import sys
import termios

steps = deque(
    (tuple(label.encode("utf-8") for label in labels), keys)
    for labels, keys in json.loads(sys.argv[1])
)
args = sys.argv[2:]
pid, terminal = pty.fork()
if pid == 0:
    termios.tcsetwinsize(0, (28, 120))
    os.execv(args[0], args)

tail = b""
while True:
    try:
        chunk = os.read(terminal, 4096)
    except OSError as error:
        if error.errno != errno.EIO:
            raise
        break
    if not chunk:
        break
    sys.stdout.buffer.write(chunk)
    sys.stdout.buffer.flush()
    visible = tail + chunk
    if steps and any(label in visible for label in steps[0][0]):
        _, keys = steps.popleft()
        if keys is None:
            keys = sys.stdin.buffer.readline().rstrip(b"\n")
            os.write(terminal, keys or b"\x03")
        else:
            os.write(terminal, keys.encode("utf-8"))
        tail = b""
    else:
        tail = visible[-120:]

os.close(terminal)
_, status = os.waitpid(pid, 0)
sys.exit(os.waitstatus_to_exitcode(status))
