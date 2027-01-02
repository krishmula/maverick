# Maverick

## No regressions

- Fix a bug by first writing a test that fails because of it. CI rejects a bug fix without a test.
- A test that needs a live site has `live_` in its name. Every other Chrome test runs on each pull request, so it must not need a model, a sign-in or the network.
- An answer that goes in only on the second try is a failure. Check `Report::first_try_failures`.
- Copy how a live control behaves into the test page, such as `app/tests/greenhouse_lists.html`.
- Before a release, run `scripts/compare/compare.py --record` on the commit to be tagged. Never accept a lost answer with `--accept` without the user's word.
- Release changes to form filling on their own.

## Glossary

**Mav**:
The planning assistant inside Maverick. The user tells it what to remember or plan, and it proposes TickTick tasks and calendar blocks for the user to confirm.

**Profile**:
One connected Google account with a name the user picks, such as Work or School. Maverick connects at most 5.
_Avoid_: Google account (when the user-named profile is meant)

**Block**:
Time set aside on the calendar to work on something, which Mav proposes and the user confirms.
_Avoid_: event (for a block Mav adds)

**Jobs tab**:
The view where the user approves, queues or skips postings, sees who to reach at each posting's company, and sees the applications sent. Approving a posting starts filling its application right away.
_Avoid_: approvals, decision board, jobs list

**General Filler**:
Maverick's application filler. It uses what it knows about a platform when it recognizes one and can also work through unfamiliar forms.

**Queue**:
Postings the user set aside in the Jobs tab to apply to together, plus those Maverick is applying to. Run queue applies to the set-aside ones at once.
_Avoid_: batch

**Needs You**:
The Jobs tab section for applications that need the user's input or review. Other applications keep moving through the queue.

**Errors**:
The Jobs tab list of approved postings Maverick could not apply to, such as a closed posting or a site it cannot fill. Approving one again tries again.
_Avoid_: failed list, problems

**Let Maverick finish**:
The Jobs tab action that hands a form back to Maverick after the user did what it needed, such as a sign-in or a missing answer. Maverick then fills the rest and presses Submit.
_Avoid_: take over, resume

**Activity log**:
The record of what Maverick and the user did with each posting, such as an approval, a filled form, a Submit press or a failure. It has its own tab and shows in each posting's pane.
_Avoid_: history, audit log

**Posts tab**:
The view for hiring posts found on LinkedIn and the notes drafted to their posters. It has four sections: Found, Drafted, Sent and Rejected.
_Avoid_: outreach tab

**Found**:
The Posts tab section that holds hiring posts with no draft yet: the queue the user drafts from or rejects. The user can add a post to it by pasting its link.
_Avoid_: waiting, queue (for the section)

**Rejected**:
A hiring post or post draft the user took out of Found or Drafted for good. It sits in its own section and can be restored.
_Avoid_: skipped (for hiring posts)

**Life tab**:
The view where the user tracks their life outside the job search. Fitness is its first part: weight, measurements, and the weekly workout schedule.
_Avoid_: fitness tab, health tab

**Settings**:
The tab where the user connects Google, TickTick, the models and Chrome, says what goes on applications and how they write, keeps their resumes, turns auto-apply on, and sees today's stats. Its panels are Connections, Models, Answers, Voice, Resumes, Auto-apply and Stats.
_Avoid_: Connections tab

**Auto-apply**:
The switch in Settings that lets Maverick approve each new posting itself and submit its completed application, when nothing blocks it and it meets the user's lowest score, platforms and companies. It leaves the Backlog alone until the user starts on it. It never authorizes LinkedIn outreach.
_Avoid_: auto-reach

**Backlog**:
The postings Auto-apply covers that were found before it was turned on. Apply to backlog in the Jobs tab has Maverick apply to them, a few at a time, until the user stops it.

**Application Confirmation**:
The Gmail label for mail that only says an application was received. Maverick archives such mail under it.

**Application Rejections**:
The Gmail label for mail that says the user will not move forward for a job. Maverick notes the rejection and archives the mail under it.
