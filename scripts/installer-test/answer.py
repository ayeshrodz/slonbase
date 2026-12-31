#!/usr/bin/env python3
"""Runs a command on a terminal of its own and answers its questions, as a person would.

    answer.py [<question> <answer>]... -- <command> [args...]

Each answer is typed when its question (a piece of the output) appears, in the order given.
The output is passed through. Exits with the command's status, or 3 when a question never came.
"""

import os
import pty
import select
import sys
import time

TIMEOUT = 900


def main(argv):
    split = argv.index("--")
    pairs, command = argv[:split], argv[split + 1 :]
    questions = list(zip(pairs[::2], pairs[1::2]))
    pid, terminal = pty.fork()
    if pid == 0:
        os.execvp(command[0], command)
    seen = b""
    end = time.monotonic() + TIMEOUT
    while time.monotonic() < end:
        if not select.select([terminal], [], [], 1)[0]:
            continue
        try:
            data = os.read(terminal, 4096)
        except OSError:  # the command has gone, and the terminal with it
            data = b""
        if not data:
            break
        sys.stdout.buffer.write(data)
        sys.stdout.flush()
        seen += data
        while questions:
            at = seen.find(questions[0][0].encode())
            if at < 0:
                break
            seen = seen[at + len(questions[0][0].encode()) :]
            os.write(terminal, questions.pop(0)[1].encode() + b"\n")
    else:
        os.kill(pid, 9)
        print(f"\nanswer.py: no end after {TIMEOUT} s", file=sys.stderr)
    # (not waitstatus_to_exitcode: EL8's Python is 3.6)
    waited = os.waitpid(pid, 0)[1]
    status = os.WEXITSTATUS(waited) if os.WIFEXITED(waited) else 1
    if questions and status == 0:
        print(f"\nanswer.py: never asked: {questions[0][0]!r}", file=sys.stderr)
        return 3
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
