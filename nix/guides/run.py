"""Runs a guide from docs/guides in a VM: the document is the test.

- A heading "#### `name`" followed by a fenced block writes that file into the working directory.
- In a ```console block, a line that starts with "$ " is a command. The lines below it are the exact output.
  "…" stands for any text within a line; a line with only "…" stands for any lines.
  A last line "[exit N]" expects that status. Without one, 0 is expected.
- "$ sudo reboot" really restarts the machine.
- Other blocks are only shown.

Every mismatch is reported with its line number; the run fails at the end.
"""
import base64
import re


def blocks(text):
    lines = text.splitlines()
    name, index = None, 0
    while index < len(lines):
        line = lines[index]
        heading = re.fullmatch(r"#### `([^`]+)`", line)
        if heading:
            name = heading.group(1)
        elif line.startswith("```"):
            start = index + 1
            index = start
            while lines[index] != "```":
                index += 1
            yield start + 1, line[3:].strip(), name, lines[start:index]
            name = None
        elif line.strip():
            name = None
        index += 1


def commands(first, lines):
    index = 0
    while index < len(lines):
        number, command = first + index, lines[index]
        assert command.startswith("$ "), f"line {number}: output without a command: {command}"
        command = command[2:]
        while command.endswith("\\"):
            index += 1
            command += "\n" + lines[index]
        index += 1
        expected = []
        while index < len(lines) and not lines[index].startswith("$ "):
            expected.append(lines[index])
            index += 1
        status = 0
        if expected and (code := re.fullmatch(r"\[exit (\d+)\]", expected[-1])):
            status = int(code.group(1))
            expected.pop()
        yield number, command, expected, status


def matches(expected, actual):
    pattern = ""
    for line in expected:
        if line == "…":
            pattern += r"(?:.*\n)*"
        else:
            pattern += ".*".join(re.escape(part) for part in line.split("…")) + r"\n"
    return re.fullmatch(pattern, "".join(line.rstrip() + "\n" for line in actual)) is not None


def run_guide(machine, path, directory):
    with open(path, encoding="utf-8") as handle:
        text = handle.read()
    machine.succeed(f"mkdir -p {directory}")
    wrong, ran = [], 0
    for first, language, name, lines in blocks(text):
        if name is not None:
            body = base64.b64encode(("\n".join(lines) + "\n").encode()).decode()
            mode = "755" if lines[0].startswith("#!") else "644"
            machine.succeed(f"mkdir -p $(dirname {directory}/{name}); echo {body} | base64 -d > {directory}/{name}; chmod {mode} {directory}/{name}")
        elif language == "console":
            for number, command, expected, status in commands(first, lines):
                ran += 1
                if command == "sudo reboot":
                    machine.shutdown()
                    machine.start()
                    machine.wait_for_unit("multi-user.target")
                    continue
                script = base64.b64encode(f"cd {directory}\n{command}\n".encode()).decode()
                code, output = machine.execute(f"echo {script} | base64 -d > /tmp/step; timeout 120 bash /tmp/step 2>&1")
                if code != status or not matches(expected, output.splitlines()):
                    wrong.append(number)
                    print(f"GUIDE line {number}: WRONG\n  $ {command}\n  expected exit {status}:\n    " + "\n    ".join(expected)
                          + f"\n  got exit {code}:\n    " + "\n    ".join(output.splitlines()))
                else:
                    print(f"GUIDE line {number}: ok")
    assert ran > 0, "the guide has no commands"
    assert not wrong, f"{len(wrong)} of {ran} commands differ from the guide, at lines {wrong}"
