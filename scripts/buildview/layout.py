"""The state of a run as lines of text, for a screen of any size and for plain output."""
from __future__ import annotations

import unicodedata
from typing import Optional

from .model import (DONE, FAILED, RUNNING, SKIPPED, STOPPED, WAITING, BuildState, Model, StepState, clock, relevant,
                    size, tail)

# A line is a list of (style, text).
Line = list[tuple[str, str]]

GLYPHS = {True: {DONE: "✓", WAITING: "·", SKIPPED: "–", FAILED: "✗", STOPPED: "■", "silent": "!", "dot": "·",
                 "bar": "█", "rest": "░", "cut": "…", "spin": "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏", "rule": "─"},
          False: {DONE: "+", WAITING: ".", SKIPPED: "-", FAILED: "x", STOPPED: "#", "silent": "!", "dot": "|",
                  "bar": "#", "rest": "-", "cut": "~", "spin": "|/-\\", "rule": "-"}}
STYLES = {DONE: "good", WAITING: "dim", SKIPPED: "dim", FAILED: "bad", STOPPED: "warn", RUNNING: "busy"}
WIDE = 64  # columns from which a step line also says where the step runs


def char_width(char: str) -> int:
    if unicodedata.combining(char) or unicodedata.category(char) in ("Cf", "Mn", "Me"):
        return 0
    return 2 if unicodedata.east_asian_width(char) in "WF" else 1


def clip(line: Line, width: int, cut: str = "…") -> Line:
    if sum(char_width(c) for _, text in line for c in text) <= width:
        return line
    out, room = [], width - 1
    for style, text in line:
        kept = ""
        for char in text:
            if char_width(char) > room:
                out.append((style, kept + cut))
                return out
            kept += char
            room -= char_width(char)
        out.append((style, kept))
    return out


def text_of(line: Line) -> str:
    return "".join(text for _, text in line)


def text_width(text: str) -> int:
    return sum(char_width(c) for c in text)


def wrap(text: str, width: int, indent: str) -> list[str]:
    """`text` in lines of at most `width` columns, each after `indent`, broken between words."""
    room = max(10, width - text_width(indent))
    lines, line = [], ""
    for word in text.split():
        while text_width(word) > room:  # a single word wider than the room: broken where it must be
            if line:
                lines.append(line)
                line = ""
            lines.append(word[:room])
            word = word[room:]
        if line and text_width(line) + 1 + text_width(word) > room:
            lines.append(line)
            line = word
        else:
            line = f"{line} {word}" if line else word
    if line:
        lines.append(line)
    return [indent + piece for piece in lines]


# Words for what a step is doing, shared by the screen and plain output ------

def crates_text(step: StepState) -> str:
    crates = step.crates
    if not crates:
        return ""
    if crates.get("total"):
        return f"{crates['done']}/{crates['total']} crates"
    if crates.get("about"):
        return f"{crates['done']} of about {crates['about']} crates"
    return f"{crates['done']} crates done"


def crate_text(build: BuildState, step: StepState, now: float) -> str:
    crates = step.crates
    name = crates.get("crate")
    if name:
        since = crates.get("since") or step.crates_at
        before = build.earlier.get("crates", {}).get(name) if crates.get("last") else None
        return f"compiling {name}, {clock(now - since)}" + (f" (last time {clock(before)})" if before else "")
    if crates.get("finished"):
        return f"{crates['finished']} done {clock(now - step.crates_at)} ago"
    return ""


def copy_numbers(step: StepState, now: float) -> tuple[Optional[float], str]:
    """The share copied, if the total is known, and the text beside it."""
    copy = step.copy
    if not copy or copy.get("ended"):
        return None, ""
    done, total, took = copy["done"], copy.get("total"), now - step.copy_since
    if total == 0:
        return None, "nothing to copy"
    parts = [f"{size(done)} of {size(total)}" if total else size(done)]
    stalled = now - step.copy_at
    if stalled >= 10:
        parts.append(f"no data for {clock(stalled)}")
    elif done and took > 0.5:
        rate = done / took
        parts.append(f"{size(rate)}/s")
        if total:
            parts.append(f"{clock((total - done) / rate)} left")
    return min(1.0, done / total) if total else None, "  ".join(parts)


def result_text(step: StepState) -> str:
    """What a finished step did."""
    if step.crates:
        compiled = step.crates.get("compiled", 0)
        if step.state == DONE and not compiled:
            return f"{step.crates['done']} crates, all unchanged"
        return crates_text(step) if step.state != DONE else f"{step.crates['done']} crates, {compiled} compiled" \
            if step.crates.get("total") else f"{step.crates['done']} crates"
    if step.copy:
        return size(step.copied) if step.copied else "nothing to copy"
    return step.note


def link_text(build: BuildState, now: float) -> tuple[str, str]:
    """The state of the connection to the build's host, with its style."""
    if build.lost:
        return "bad", "Connection to the remote build machine lost"
    if build.beat is None:
        return "", ""
    quiet = build.silent(now)
    if quiet is not None:
        return "bad", f"No answer from the remote build machine for {clock(quiet)}. The connection may be lost"
    return "good", "Remote build machine answers" + (f", load {build.load}" if build.load else "")


def left_text(build: BuildState, now: float) -> str:
    left = build.left(now)
    if left is None:
        return ""
    return "under 1 min left (estimate)" if left < 60 else f"about {round(left / 60)} min left (estimate)"


# The screen -----------------------------------------------------------------

class Screen:
    def __init__(self, model: Model, unicode: bool = True):
        self.model = model
        self.glyphs = GLYPHS[unicode]
        self.verbose = False
        self.log: Optional[str] = None
        self.confirm = False
        self.tails: dict[str, list[str]] = {}

    def next_log(self) -> None:
        names = [None, *self.model.builds]
        self.log = names[(names.index(self.log) + 1) % len(names)]

    def render(self, now: float, width: int, height: int) -> list[Line]:
        lines = self._log_page(height) if self.log else self._steps_page(now, width, height)
        lines = lines[:max(0, height - 1)]
        lines += [[]] * (height - 1 - len(lines))
        lines.append(self._footer(width))
        return [clip(line, width, self.glyphs["cut"]) for line in lines]

    def _footer(self, width: int) -> Line:
        if self.confirm:
            running = [b.title for b in self.model.builds.values() if b.ended is None]
            what = " and ".join(running) if width >= 50 else "the build"
            return [("warn", f" Stop {what}? "), ("bold", "y"), ("", " stop  "), ("bold", "n"), ("", " go on")]
        keys = [("l", "next log" if self.log else "log"), ("v", "less" if self.verbose else "verbose"), ("q", "stop")]
        return [part for key, word in keys for part in (("bold", f" {key}"), ("dim", f" {word} "))]

    def _log_page(self, height: int) -> list[Line]:
        build = self.model.builds[self.log]
        head: Line = [("bold", f" {build.title} log "), ("dim", str(self.model.log(build)))]
        return [head, *([("", line)] for line in self.tails.get(build.name, [])[-max(1, height - 2):])]

    def _steps_page(self, now: float, width: int, height: int) -> list[Line]:
        head = self._head(now, width)
        room = height - 1 - len(head)
        wanted = 8 if self.verbose else 0
        # Until everything fits: finished and waiting builds fold, then finished steps,
        # waiting steps, all but the running step, and its details.
        body: list[Line] = []
        for fold in range(6):
            body = [line for build in self.model.builds.values() for line in self._build(build, now, width, fold)]
            if len(body) + wanted <= room:
                break
        if self.verbose:
            body += self._output(room - len(body), width)
        return head + body

    def _head(self, now: float, width: int) -> list[Line]:
        model = self.model
        left: Line = [("bold", f" {model.title}")]
        versions = f" {self.glyphs['dot']} ".join(f"{name} {value}" for name, value in model.versions.items())
        took = clock((model.ended or now) - model.started)
        lines = [left]
        if versions and width >= WIDE:
            left.append(("dim", f"   {versions}"))
        elif versions:
            lines.append([("dim", f" {versions}")])
        left.append(("bold", took.rjust(max(1, width - 1 - len(text_of(left))) if width >= WIDE else len(took) + 2)))
        # One line for a host that both builds use; the worst state wins.
        links = [link_text(build, now) for build in model.builds.values()]
        links = sorted((link for link in links if link[1]), key=lambda link: link[0] != "bad")
        if links:
            style, text = links[0]
            mark = self.glyphs["silent"] if style == "bad" else self.glyphs[DONE]
            first, _, rest = text.partition(". ")
            lines.append([(style, f" {mark} {text if width >= WIDE else first}")])
            if rest and width < WIDE:
                lines.append([(style, f"   {rest}")])
        return lines

    def _build(self, build: BuildState, now: float, width: int, fold: int) -> list[Line]:
        rule = self.glyphs["rule"]
        head: Line = [("dim", rule), (STYLES[build.state] if build.ended else "bold", f" {build.title} ")]
        facts = []
        if build.ended:
            facts.append(f"{build.state} in {clock(build.seconds(now))}")
            facts.append(build.result)
        elif build.started is None:
            facts.append(WAITING + " (optional)" * build.optional)
        else:
            facts.append(left_text(build, now))
        if build.warnings:
            facts.append(f"{build.warnings} warning{'s' * (build.warnings != 1)}")
        facts = [fact for fact in facts if fact]
        below: list[Line] = []
        while facts and text_width(text_of(head)) + 3 + text_width(", ".join(facts)) > width:
            # Too long for the heading: the last facts go below it, wrapped, never cut off.
            below = [[("", piece)] for piece in wrap(facts.pop(), width, "  ")] + below
        if facts:
            head.append(("", "  " + ", ".join(facts) + " "))
        head.append(("dim", rule * max(0, width - len(text_of(head)))))
        lines = [head, *below]
        # Finished builds and builds that have not started yet fold first.
        if fold >= 1 and (build.ended and not build.failed or build.started is None):
            return lines
        # One line stands for all finished steps, and one for all waiting ones.
        for step in build.steps:
            finished = step.state in (DONE, SKIPPED)
            if fold >= 2 and finished or fold >= 3 and step.state == WAITING:
                group = [s for s in build.steps if (s.state in (DONE, SKIPPED)) == finished and
                         (finished or s.state == WAITING)]
                if fold < 4 and step is group[0]:
                    words = f"{len(group)} step{'s' * (len(group) != 1)} {'done' if finished else 'to go'}"
                    spent = f"  {clock(sum(s.spent for s in group))}" if finished else ""
                    lines.append([(STYLES[step.state], f"  {self.glyphs[DONE if finished else WAITING]} "),
                                  ("dim", words + spent)])
                continue
            shown = self._step(build, step, now, width)
            lines += shown if fold < 5 else [shown[0], *shown[1:][-1:]]
        return lines

    def _step(self, build: BuildState, step: StepState, now: float, width: int) -> list[Line]:
        wide = width >= WIDE
        silent = bool(build.lost) or build.silent(now) is not None
        if step.state == RUNNING:
            spin = self.glyphs["spin"]
            mark = self.glyphs["silent"] if silent else spin[int(now * 5) % len(spin)]
        else:
            mark = self.glyphs[step.state]
        style = "bad" if step.state == RUNNING and silent else STYLES[step.state]
        took = clock(step.seconds(now)) if step.state not in (WAITING, SKIPPED) else ""
        label = max(len(s.label) for b in self.model.builds.values() for s in b.steps)
        line: Line = [(style, f"  {mark} "), ("dim" if step.state in (WAITING, SKIPPED) else "bold" if
                                             step.state == RUNNING else "", step.label.ljust(label)),
                      ("", took.rjust(7))]
        result = result_text(step) if step.state in (DONE, FAILED, STOPPED) else \
            step.state if step.state == SKIPPED else ""
        extra: list[Line] = []
        if wide:
            place = max(len(s.where) for b in self.model.builds.values() for s in b.steps)
            line.append(("dim", f"  {step.where.ljust(place)}  "))
        if result:
            if text_width(text_of(line)) + 2 + text_width(result) <= width:
                line.append(("dim", ("" if wide else "  ") + result))
            else:  # too long beside the step: below it, wrapped, never cut off
                extra = [[("dim", piece)] for piece in wrap(result, width, " " * 6)]
        lines = [line, *extra]
        if step.state != RUNNING:
            return lines
        pad = " " * 6
        if not wide and step.where:
            lines.append([("dim", pad + step.where)])
        if step.note:
            lines.append([("", pad + step.note)])
        share, copying = copy_numbers(step, now)
        if copying:
            if share is not None:
                cells = 20 if wide else 10
                full = int(share * cells)
                bar = self.glyphs["bar"] * full + self.glyphs["rest"] * (cells - full)
                copying = f"{int(share * 100):3}%  {copying}"
                if wide:
                    lines.append([("busy", pad + bar), ("", copying)])
                else:
                    percent, _, rest = copying.partition("  ")
                    amount, _, speed = rest.partition("  ")
                    lines += [[("busy", pad + bar), ("", f"{percent} {speed}")], [("", pad + amount)]]
            else:
                lines.append([("", pad + copying)])
        crate = crate_text(build, step, now)
        if step.crates:
            parts = [crates_text(step), crate]
            if wide:
                lines.append([("", pad + ", ".join(p for p in parts if p))])
            else:
                name, _, took = crate.partition(", ")
                lines += [[("", pad + p)] for p in (parts[0], took, name) if p]
        before = build.earlier.get("steps", {}).get(step.key)
        if step.crates and before and "last time" not in crate:
            lines.insert(1, [("dim", f"{pad}last time {clock(before)}")])
        return lines

    def _output(self, room: int, width: int) -> list[Line]:
        builds = [b for b in self.model.builds.values() if b.ended is None] or list(self.model.builds.values())
        each = room // max(1, len(builds))
        lines: list[Line] = []
        for build in builds:
            if each >= 2:
                lines.append([("dim", f"{self.glyphs['rule']} {build.title} output")])
                lines += [[("dim", line)] for line in self.tails.get(build.name, [])[-(each - 1):]]
        return lines


# Plain output -----------------------------------------------------------------

def status_line(build: BuildState, now: float) -> str:
    """One line for a log: what the build is doing right now."""
    step = build.running
    if step is None:
        return f"[{build.name}] {build.state}"
    share, copying = copy_numbers(step, now)
    parts = [step.note, crates_text(step), crate_text(build, step, now),
             f"{int(share * 100)}%" if share is not None else "", copying, link_text(build, now)[1],
             left_text(build, now)]
    where = f" ({step.where})" if step.where else ""
    return (f"[{build.name}] {step.label}{where}: running for {clock(step.seconds(now))}"
            + "".join(f", {part}" for part in parts if part))


def step_line(build: BuildState, step: StepState) -> str:
    where = f" ({step.where})" if step.where else ""
    if step.state == RUNNING:
        return f"[{build.name}] {step.label}{where}: started"
    result = result_text(step)
    return f"[{build.name}] {step.label}: {step.state} in {clock(step.spent)}" + (f", {result}" if result else "")


# The end ------------------------------------------------------------------------

def summary(model: Model) -> list[str]:
    now = model.ended or model.started
    builds = list(model.builds.values())
    good = all(b.state == DONE for b in builds if not b.optional)
    versions = ", ".join(f"{name} {value}" for name, value in model.versions.items())
    word = "finished" if good else "stopped" if model.cancelled else "failed"
    lines = ["", f"{model.title} {word} after {clock(now - model.started)}" + (f": {versions}" if versions else "")]
    for build in builds:
        if build.state in (FAILED, STOPPED):
            continue
        times = ", ".join(f"{s.label[:1].lower()}{s.label[1:]} {clock(s.spent)}" for s in build.steps if s.state == DONE and s.spent >= 1)
        state = f"{build.state} in {clock(build.seconds(now))}" if build.started is not None else "not started"
        warned = f", {build.warnings} warning{'s' * (build.warnings != 1)}" if build.warnings else ""
        lines.append(f"  {build.title}: {state}{warned}" + (f" ({times})" if times else ""))
        lines += [f"    {item['what']}, {size(item['size'])}: {item['path']}" for item in build.installed]
        lines += [f"    {build.result}"] if build.result else []
    for build in builds:
        if build.state not in (FAILED, STOPPED):
            continue
        step = build.failed
        at = f" at step \"{step.label}\"" + (f" ({step.where})" if step.where else "") if step else ""
        code = "" if build.state == STOPPED else f", exit code {build.code}"
        lines.append(f"  {build.title}: {build.state}{at} after {clock(build.seconds(now))}{code}"
                     + " (optional: the rest of the build is not affected)" * build.optional)
        lines += [f"    {build.result}"] if build.result else []
        if build.state == FAILED and not build.optional:
            if build.lost:
                lines.append(f"    The connection to the remote build machine was lost. Run the same command again to go on from "
                             "what is already compiled there.")
            lines += [f"    | {line}" for line in relevant(tail(model.log(build)))]
    started = [b for b in builds if b.started is not None]
    lines += [f"  {'Full log' if b.state == FAILED else 'Log'} of {b.title}: {model.log(b)}" for b in started]
    if good:
        lines += [text for name, text in model.closing.items() if name in model.builds]
    return lines
