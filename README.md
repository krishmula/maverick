<div align="center">
  <img src="assets/icon/sunset.png" width="128" alt="Maverick icon">
  <h1>Maverick</h1>
  <p>A local-first macOS desktop app for job search, LinkedIn outreach, and daily planning.</p>
  <p>Built in Rust with <a href="https://www.gpui.rs">GPUI</a> and a local Chrome extension that works inside the browser you already use.</p>
  <p>
    <a href="#what-maverick-does">Features</a> ·
    <a href="#install">Install</a> ·
    <a href="#application-platforms">Platforms</a> ·
    <a href="#configure-maverick">Configuration</a> ·
    <a href="#cli-reference">CLI</a> ·
    <a href="#development">Development</a>
  </p>
</div>

## What Maverick does

Maverick brings your job search and schedule into one macOS window. Every posting, draft, and chat stays in a local SQLite database, and every secret stays in your macOS Keychain.

- **Jobs tab.** Pulls new software and AI postings from [Simplify's New-Grad list](https://github.com/SimplifyJobs/New-Grad-Positions) every hour from 8:00 AM to 11:00 PM Pacific time, or syncs with a linked Google Sheet. You can also paste any job link directly into the tab. Scores each posting against your background, lets you approve, set aside in the **Queue**, or skip postings, and fills application forms in background Chrome tabs. Shows who you can reach at each company, tracks failures in **Errors**, and hands forms back via **Let Maverick finish** after a sign-in or verification step.
- **Posts tab.** Sweeps LinkedIn every two hours for hiring posts, filters out third-party recruiters, and organizes posts into **Found**, **Drafted**, **Sent**, and **Rejected**. You can also paste any LinkedIn post link into **Found**. Drafts connection notes, messages, InMails, and Gmail drafts in your own writing style.
- **Mav.** A planning assistant connected to TickTick and up to 5 Google **Profiles**. Ask Mav to schedule prep time, follow up on applications, or reschedule tasks. Mav proposes TickTick tasks and calendar **Blocks** as confirmation cards and writes nothing until you click **Confirm**. After you submit an application, Mav offers a one-week follow-up task.
- **Activity log and Tabs.** The **Activity log** records every approval, form fill, submission, and failure. **Tabs** searches open tabs across Chrome and switches to the one you pick.
- **Settings.** Seven panels manage **Connections** (Google Profiles, TickTick, Chrome, Workday sign-in, and optional Apollo and Hunter email keys), **Models**, **Answers**, **Voice**, **Resumes**, **Auto-apply**, and daily **Stats** with quiet-source alerts.

## Install

### Requirements

- macOS 11 or later (Apple silicon or Intel).
- Google Chrome 116 or later (Arc, Brave, Vivaldi, Edge, Chrome Canary, and Chromium are also registered for native messaging).
- `pdftotext` (`brew install poppler`) if you attach multiple resumes in **Settings > Resumes**.
- Rust (edition 2024) and Xcode only if you build from source.

### Download the app

1. Download the latest `.dmg` from [Releases](https://github.com/krishmula/maverick/releases). One universal build runs on both Apple silicon and Intel Macs.
2. Open the disk image and drag **Maverick** into **Applications**. Start Maverick from **Applications**, because Chrome records the app path on first launch.
3. Because the app is ad-hoc signed and not notarized by Apple, macOS blocks the first launch with "Maverick Not Opened". Click **Done**, open **System Settings > Privacy & Security**, and click **Open Anyway**, or remove the quarantine attribute:

```sh
xattr -dr com.apple.quarantine /Applications/Maverick.app
```

When a newer release is available on GitHub, the top bar shows **update vX.Y.Z**. Click it to open the release page. Notifications work only when Maverick runs from `/Applications/Maverick.app` or `~/Applications/Maverick.app`.

### First launch and Chrome setup

On first launch, a setup guide walks through choosing a model, connecting TickTick, connecting Google, connecting Chrome, and entering your details. Only the model step is required. You can reopen the guide later from **Settings**.

On every start, Maverick writes the unpacked **Maverick Bridge** extension to `~/Library/Application Support/dev.maverick.app/extension` and registers its native messaging host with Chrome. Load the extension once:

1. Open `chrome://extensions` in Chrome and turn on **Developer mode**.
2. In Maverick, click **Show folder** under **Settings > Connections**.
3. Drag the `extension` folder onto the `chrome://extensions` page.

After an app update, Maverick asks the extension to reload itself.

## Application platforms

Approving a posting in the **Jobs tab** starts filling its form immediately. Setting postings aside adds them to the **Queue**, where **Run queue** fills up to 3 forms at a time in background Chrome tabs grouped under a **Maverick** tab group.

| Platform | Form filling | Submit behavior |
|---|---|---|
| Ashby (`jobs.ashbyhq.com`) | Tailored filler | Submits when auto-submit is on and no required fields or essays remain |
| Greenhouse (`job-boards.greenhouse.io`, `boards.greenhouse.io`, `eu.` variants) | Tailored filler | Submits when auto-submit is on and no required fields or essays remain |
| Lever | Tailored filler | Submits when auto-submit is on and no required fields or essays remain |
| Workday (`*.myworkdayjobs.com`, `*.myworkdaysite.com`) | Tailored multi-page filler with Keychain sign-in | Submits when auto-submit is on and no required fields or essays remain |
| iCIMS | Tailored filler | Stops before Submit so you review and submit |
| Amazon Jobs | Tailored filler with Keychain sign-in | Stops before Submit so you review and submit |
| Eightfold | Tailored filler | Stops before Submit so you review and submit |

When a site emails a verification or sign-in code, Maverick reads the code from your connected Gmail account (with read-only permission). If a site requires a manual sign-in, CAPTCHA, or missing answer, Maverick pauses and notifies you. After you handle that step in Chrome, click **Let Maverick finish** to complete the form.

### Workday and Amazon sign-in credentials

Configure your Workday sign-in under **Settings > Connections**, or store your Workday and Amazon Jobs credentials directly in your macOS Keychain:

```sh
security add-generic-password -s dev.maverick.workday -a <email> -w
security add-generic-password -s dev.maverick.amazon -a <email> -w
```

Add `-U` to update an existing password. Maverick reads the Keychain item only during a fill that reaches a sign-in page and never writes passwords to disk or logs.

## Configure Maverick

### Models

Maverick calls language models through CLI tools you are already signed in to, or through API keys stored in your macOS Keychain. You can assign a different provider and model to each job (**Mav chat**, **Form filling**, and **Scoring**) in **Settings > Models**. Without a custom choice, every job uses **Claude Code** with `sonnet`.

| Provider | Kind | Default model | Setup |
|---|---|---|---|
| Claude Code | CLI | `sonnet` | Install Claude Code and run `claude` once to sign in |
| Codex | CLI | CLI default | `npm i -g @openai/codex`, then `codex login` |
| OpenCode | CLI | CLI default | Install from opencode.ai, then `opencode auth login` |
| Anthropic | API key | `claude-opus-5-5` | Add your key in **Settings > Models** or via CLI |
| OpenAI | API key | `gpt-5-mini` | Add your key in **Settings > Models** or via CLI |
| OpenRouter | API key | `openrouter/auto` | Add your key in **Settings > Models** or via CLI |

### Answers and voice

Your profile, standard form rules, facts, resume path, and target roles live in `~/Library/Application Support/dev.maverick.app/answers.json` and can be edited in **Settings > Answers**:

```json
{
	"name": "Ada Example",
	"legal_name": { "first": "Augusta Ada", "last": "Example" },
	"email": "ada@example.com",
	"phone": "+1 415 555 0100",
	"resume": "/Users/ada/Documents/resume.pdf",
	"location": "Springfield, Illinois",
	"rules": [
		{ "any": ["linkedin"], "answer": "https://www.linkedin.com/in/ada-example" },
		{ "any": ["require sponsorship"], "not": ["without"], "answer": "no" }
	],
	"facts": [
		"Lives in Springfield, Illinois, in the Central time zone."
	],
	"background": [
		"Software Engineer at Example Robotics, 2023 to present."
	],
	"target": [
		"Full-time backend or infrastructure roles in the United States."
	],
	"standing": {
		"agrees_to_terms": true,
		"pay": "posted-midpoint"
	}
}
```

Fixed rules run first, so repeated questions always receive the same answer. The model fills remaining factual questions from `facts` and drafts essays from `background` (or from the resume variant selected in **Settings > Resumes**). To check which required questions on open Ashby and Greenhouse forms your answers do not cover yet, run `maverick gaps`.

To keep outreach drafts and essays in your own style, edit **Settings > Voice** or `~/Library/Application Support/dev.maverick.app/voice.json`:

```json
{
	"rules": ["End with one clear ask.", "Keep notes under 280 characters."],
	"examples": [
		{
			"slot": "note",
			"about": "an engineer who posted the role",
			"text": "Hi Bo, I saw your post about the Backend Engineer role and would love to connect."
		}
	]
}
```

### Google Profiles, TickTick, and email lookup

- **Google Profiles.** Create a **Desktop app** OAuth client in the [Google Cloud console](https://console.cloud.google.com/) with the Sheets, Drive, Gmail, and Calendar APIs enabled. Paste the client ID and secret in **Settings > Connections**, then connect up to 5 named **Profiles** (such as Work or School). For each **Profile**, choose which calendars Mav reads and which **Profile** receives new **Blocks**.
- **TickTick.** Create a personal API token in TickTick under **Settings > Account > API Token**, then paste it in **Settings > Connections**. Pick your default list and hide any lists you do not want Mav to read.
- **Email lookup.** When drafting an email to a hiring contact, Maverick checks your imported LinkedIn `Connections.csv`, the post text, optional Apollo.io or Hunter.io keys configured in **Settings > Connections**, LinkedIn Contact Info, GitHub, and company domain patterns. Email drafts save to Gmail Drafts and are never sent automatically.

### Auto-apply and safety limits

**Auto-apply** in **Settings** is off by default. Maverick never approves a job posting on its own. When you turn **Auto-apply** on:

- For postings you approved, Maverick sends LinkedIn drafts to up to 2 best-match people at that company, scoped to the platforms and excluded companies you configure.
- For hiring posts, Maverick sends waiting drafts without manual review.
- Built-in pacing caps automated LinkedIn sends at 20 per day, 2 per company per day, and 4 per run, with 30 to 90 seconds between sends. Sending stops after 2 consecutive failures.

### Google Sheet tracker sync

Maverick works standalone with its local database, or you can link a Google Sheet tracker:

```sh
maverick tracker link "Tracker"
```

When linked, each hourly pass syncs the sheet into `maverick.db`, appends newly found Simplify postings to the `Found` tab, and writes scoring decisions only into rows whose status is still `Found`. You can also import an exported `.xlsx` file with `maverick import-tracker "/path/to/tracker.xlsx"`.

## CLI reference

Most setup and daily actions live in the window. For optional CLI commands, run `/Applications/Maverick.app/Contents/MacOS/maverick` directly or link it once into your `PATH`:

```sh
ln -sf /Applications/Maverick.app/Contents/MacOS/maverick /usr/local/bin/maverick
```

Running `maverick` with no arguments launches the desktop app. Only one copy runs at a time.

| Command | Purpose |
|---|---|
| `maverick run` | Run one intake and scoring pass now |
| `maverick score [--limit <n>] [--dry-run]` | Score unreviewed postings |
| `maverick check-rules` | Compare deterministic title and location rules against stored decisions |
| `maverick check-scores [count]` | Re-score recent postings and report agreement |
| `maverick gaps [--limit <n>] [--answers]` | Audit open Ashby and Greenhouse forms for missing answers |
| `maverick tracker [link <name>]` | Show or link a Google Sheet tracker |
| `maverick import-tracker <file.xlsx>` | Import postings and applications from an Excel export |
| `maverick models list \| check [provider] \| key <provider> \| forget <provider> \| use <mav\|forms\|scoring> <provider> [model]` | Inspect, test, and configure LLM providers |
| `maverick google client <id> \| add \| list \| check \| remove <email>` | Manage Google OAuth client and Profiles |
| `maverick ticktick token \| today \| forget` | Manage TickTick token and print today's agenda |
| `maverick linkedin connections <Connections.csv> \| check \| sweep \| drafts \| try-draft <post> <slot>` | Import LinkedIn connections, run lookups, and test drafts |
| `maverick email sync \| list \| keys \| find <name> <company> \| draft-post <post> <to> \| save-gmail <id>` | Find contact emails and create Gmail drafts |
| `maverick mav "<message>"` | Preview what Mav proposes without writing anything |
| `maverick notify [title]` | Send a test macOS notification |

## Development

### Run from source

```sh
cargo run --release -p maverick
```

### Run tests

```sh
cargo test --workspace
```

Note that `cargo test --workspace` writes and deletes a temporary `dev.maverick.test-*` item in your login Keychain.

Browser end-to-end tests in `app/tests/chrome.rs` are marked `#[ignore]` and require a [Chrome for Testing](https://googlechromelabs.github.io/chrome-for-testing/) binary (standard Chrome blocks `--load-extension`):

```sh
MAVERICK_E2E_CHROME="/path/to/Google Chrome for Testing" \
	cargo test -p maverick --test chrome -- --ignored --nocapture
```

Live ATS tests accept `MAVERICK_E2E_ASHBY`, `MAVERICK_E2E_GREENHOUSE`, `MAVERICK_E2E_WORKDAY`, and `MAVERICK_E2E_WORKDAY_OPEN`. Live tests fill forms with made-up values and never submit.

### Project layout

| Path | Contents |
|---|---|
| `core/` | `maverick-core` crate: Chrome bridge, CDP page controller, form fillers, intake, scorer, LinkedIn outreach, email finder, Mav, Google and TickTick clients, and SQLite store. No UI code. |
| `app/` | `maverick` crate: GPUI desktop app built with [GPUI Kit](https://gpui-kit.com), CLI entrypoint, background schedulers, and macOS notification and icon integration. |
| `extension/` | Manifest V3 Chrome extension (**Maverick Bridge**) that reports open tabs and forwards DevTools commands. |
| `assets/icon/` | Five SVG and PNG app icon variants (Stealth, Sunset, Arctic, Neon, Crimson) and `build.sh` (requires `brew install librsvg`). |
| `scripts/` | `bundle.sh` for building `Maverick.app`, `.dmg`, and `.zip` artifacts into `target/dist/`. |

### How the Chrome bridge works

Chrome launches the `maverick` binary as a native messaging host (`dev.maverick.bridge`). In relay mode, the binary copies messages between Chrome's standard streams and a local Unix socket (`bridge.sock`) owned by the running desktop app. Maverick opens no network port, and only the current macOS user can connect to the socket.

To fill forms or read LinkedIn pages, `core/src/page.rs` sends Chrome DevTools Protocol commands through the extension's `chrome.debugger` API. Maverick attaches to a tab only while acting on it, so it works inside your existing signed-in browser session.

### Data directory and Keychain

All local files live under `~/Library/Application Support/dev.maverick.app/`:

- `maverick.db` for postings, applications, decisions, activity log, hiring posts, outreach drafts, and Mav chats.
- `answers.json`, `voice.json`, `models.json`, `google-accounts.json`, `ticktick.json`, `tracker-sheet.json`, `auto-apply`, and `auto-apply-scope.json`.
- `extension/` and `bridge.sock` for the Chrome bridge.

Secrets are stored only in the macOS Keychain under `dev.maverick.api-key`, `dev.maverick.google-client`, `dev.maverick.google`, `dev.maverick.ticktick`, `dev.maverick.email-key`, `dev.maverick.workday`, and `dev.maverick.amazon`.

### Make a release

1. Bump `version` in `app/Cargo.toml` and `core/Cargo.toml`, and merge into `main`.
2. Tag the release commit and push the tag:

```sh
git tag v0.11.1 && git push origin v0.11.1
```

The GitHub Actions `Release` workflow verifies that the tag matches `app/Cargo.toml`, runs `scripts/bundle.sh`, and attaches the `.dmg` and `.zip` to a new GitHub release. To build the same bundle locally, run `scripts/bundle.sh`.
