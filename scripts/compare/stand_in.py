#!/usr/bin/env python3
"""Stands in for the `claude` command while two versions are compared. The same question always gets
the same answer, so a difference between the versions comes from the versions.

It gives the saved answer whose words are in the question, else the first option, else fixed text. It
answers a question once: an answer that goes in only on the second try is a failure. It shows that an
answer reaches the form, and says nothing about whether a real model would pick the right one.
"""

import json
import re
import sys

ASKED = re.compile(r"^(\d+)\. \((?=yes or no|date|location|long text|one of|select all|telephone|email|searchable|text)", re.M)
SAVED = re.compile(r"^- A\d+: To a question with any of (\[.*?\])(?:, without (\[.*?\]))?, the applicant answers (\".*\")\.$", re.M)
# Maverick adds these once an answer it had did not go in, or fits none of the options.
SECOND_TRY = ("[retry: ", "[entry failed: ", "[saved answer: ", "[match this saved value", "[the applicant saved these")
NO_CHOICE = re.compile(r"^\W*$|^\W*(select|choose|pick|please select)\b", re.I)
FIXED = {
    "yes or no": "yes",
    "date": "2027-02-01",
    "telephone": "+1 415 555 0100",
    "email": "ada@example.com",
    "long text": "I built a job queue in Rust at Example Robotics.",
    "text": "I built a job queue in Rust.",
}


def plain(text):
    return " ".join(text.split()).lower()


def questions_in(request):
    """Each question as its number, kind, options and title."""
    _, found, listed = request.rpartition("\nQuestions:\n")
    listed = re.split(r"\n\nThe form requires ", listed)[0]
    # A title can hold lines that look like a question, and only the next number starts one.
    starts = []
    for start in ASKED.finditer(listed):
        if int(start[1]) == len(starts) + 1:
            starts.append(start)
    if not found or not starts:
        raise ValueError("the request lists no questions")
    asked = []
    for start, end in zip(starts, [*(one.start() for one in starts[1:]), len(listed)]):
        text = listed[start.end() : end]
        options = []
        if text.startswith(("one of ", "select all")):
            kind = "one" if text.startswith("one of ") else "several"
            options, after = json.JSONDecoder().raw_decode(text, text.index("["))
            title = text[after:].removeprefix(") ")
        else:
            kind, _, title = text.partition(") ")
        asked.append((int(start[1]), kind, options, title))
    return asked


def saved_in(request):
    told = request.partition("\nThe application is for: ")[0]
    return [(json.loads(any_of), json.loads(without or "[]"), json.loads(answer)) for any_of, without, answer in SAVED.findall(told)]


def option_like(options, wanted):
    wanted = plain(wanted)
    word = re.compile(rf"{re.escape(wanted)}\b")
    for fits in (wanted.__eq__, word.match, lambda one: len(wanted) > 3 and wanted in one):
        for option in options if wanted else []:
            if fits(plain(option)):
                return option
    return next((option for option in options if not NO_CHOICE.match(option)), None)


def answer_to(kind, options, title, saved, location):
    if any(mark in title for mark in SECOND_TRY):
        return None
    # The versions match a title without what they add to it.
    own = plain(re.split(r" \((?=This follows the question: )| \[(?=input: |field: |validation: )", title)[0])
    known = [answer for any_of, without, answer in saved if any(plain(one) in own for one in any_of) and not any(plain(one) in own for one in without)]
    if len(set(known)) > 1:
        return None
    if options:
        return option_like(options, known[0] if known else "")
    if known and not (kind == "yes or no" and known[0] not in ("yes", "no")):
        return known[0]
    if kind == "location":
        return location
    if kind == "text" and re.search(r"\[input: number\b|\bhow many\b|\byears of\b", title, re.I):
        return "5"
    return FIXED.get(kind)


def reply_to(request):
    asked = questions_in(request)
    saved = saved_in(request)
    fact = re.search(r"^- (F\d+): ", request, re.M)
    lives = re.search(r"^- F\d+: Current location: (.+)\.$", request, re.M)
    answers = []
    for number, kind, options, title in asked:
        answer = answer_to(kind, options, title, saved, lives and lives[1])
        answers.append(
            {
                "id": number,
                "asks": "fact",
                "uses": [fact[1]] if fact else [],
                "missing": None if answer else "the stand-in has no answer, or gave its only one",
                "answer": answer,
                "basis": "a stand-in for the model",
                "written": kind == "long text",
            }
        )
    return {"answers": answers}


if __name__ == "__main__":
    try:
        print(json.dumps({"structured_output": reply_to(sys.stdin.read())}))
    except ValueError as error:
        sys.exit(f"the stand-in could not read the request: {error}")
