"""Module docstring for the probe.

Second paragraph of the docstring.
"""

import os
from dataclasses import dataclass, field

MAX_AGENTS = 8


@dataclass
class Agent:
    """An agent running in a pane."""

    name: str
    pid: int = 0
    tags: list = field(default_factory=list)

    def label(self) -> str:
        if self.pid > 0:
            return f"{self.name} ({self.pid})"
        elif self.pid < 0:
            return "dead"
        else:
            return self.name

    @property
    def alive(self):
        return self.pid > 0


def spawn(name, *args, **kwargs):
    agent = Agent(name,
                  pid=os.getpid(),
                  tags=[a for a in args
                        if a])
    try:
        result = {
            "name": agent.name,
            "args": list(args),
        }
    except (ValueError, KeyError) as exc:
        print("failed:", exc)
        raise
    finally:
        pass
    with open(os.devnull) as fh:
        fh.read()
    return result


def compute(values):
    total = 0
    for v in values:
        if v is None:
            continue
        total += v
    while total > 100:
        total //= 2
    return total


if __name__ == "__main__":
    print(spawn("probe", 'x', "y"), compute([1, 2, None]))
