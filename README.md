<div align="center">
  <img src="assets/icon/sunset.png" width="128" alt="Maverick icon">
  <h1>Maverick</h1>
  <p>A local-first macOS app for job search, LinkedIn outreach, and daily planning.</p>
</div>

Maverick is built in Rust with [GPUI](https://www.gpui.rs) and connects to the Chrome you already use through a local extension. Your data stays in a local SQLite database and your secrets stay in the macOS Keychain.

## Features

- **Dashboard.** After Setup, Maverick opens here. Ask Mav to plan your day, check upcoming calendar blocks and TickTick tasks, and jump to work that needs your attention. The agenda uses local time. Application and LinkedIn counts use Pacific time.
- **Jobs tab.** Discover, score, and auto-fill job applications in Chrome.
- **Posts tab.** Find hiring posts on LinkedIn and draft outreach in your voice.
- **Life tab.** Type your weight, click a pixel body to measure it, and plan and tick off your training week.
- **Mav.** Plan your day with TickTick tasks and Google Calendar **Blocks**.
- **Bring your own model.** Use local coding CLIs or your own API keys from Anthropic, OpenAI, Gemini, Mistral, or OpenRouter.

## Needs You

Applications that need input or review move here immediately. The queue keeps working.

Click a posting in **Needs You** or **Queue** to read it in the side pane. **Open application** on the posting, or Enter, brings its tab forward.

For Eightfold applications, Maverick uses the session in your connected Chrome window. To start Google sign-in automatically, put each career site's exact hostname on its own line in `~/Library/Application Support/dev.maverick.app/eightfold-google-sites.txt`. For example, Microsoft Careers uses `apply.careers.microsoft.com`. Add only sites where you already use Google.

Maverick starts Google sign-in once per posting in that tab. If sign-in stops, **Let Maverick finish** can start it one more time. To select an account automatically, save its full email address in `eightfold-google-account.txt` beside the sites file. Maverick selects a single exact match on Google's account chooser. It can also continue when Google confirms you're signing back in to eightfold.ai with that account. If the account is missing, several entries match, or Google requires verification or consent, finish that step in Chrome. Maverick continues when the tab returns to the posting. If the form appears in place and stays in **Needs You**, click **Let Maverick finish**.

In **Settings → Connections → Chrome**, choose 5, 15 (default), 30 or 60 minutes of inactivity, or **Never**. Maverick checks background tabs about every 30 seconds and unloads those nobody used for that long, so they stop using memory. The tab stays in the tab strip. These tabs stay loaded:

- the tab in front of each window
- an application that may already be sent, such as after a press of Submit
- a tab you opened on a site other than Ashby, Greenhouse and Workday, because Maverick cannot save your edits there
- a tab whose page moved on after Maverick stopped, such as after you signed in

When you open an unloaded tab, Maverick fills the form again from its first page and leaves it for your review. **Let Maverick finish** fills an unloaded form again too, and submits it only if you never opened its tab. If you close the tab or restart the browser, choose **Reopen application** in **Needs You**. If the browser reopened the tab itself, review it first. **Restore answers** can replace values in that tab. Neither action submits the application.

Maverick keeps application-specific model answers and supported edits in its local SQLite database. It reuses the original resume and transcript paths, reads your current standard answers and applies your edits last, including fields you cleared. It matches field identifiers and wording before restoring values. Recording a submission or choosing **Skip** removes the application’s saved answers.

Manual edits are saved while Maverick is connected, on forms the extension can read. Custom widgets, fields without stable identifiers and labels, and changes inside embedded frames may need to be entered again. Passwords and verification codes are excluded. Check the form before choosing **Let Maverick finish**.

## Install

Requires macOS 11+ (Apple silicon or Intel) and Chrome 116+ (or Arc, Brave, Vivaldi, Edge, or Chromium).

1. Download the `.dmg` from [Releases](https://github.com/krishmula/maverick/releases) and drag **Maverick** into **Applications**.
2. Because the app is not notarized by Apple, clear the quarantine flag once (or click **Open Anyway** in **System Settings > Privacy & Security**):

```sh
xattr -dr com.apple.quarantine /Applications/Maverick.app
```

3. Open Maverick and follow the setup guide to pick a model and load the **Maverick Bridge** extension from `chrome://extensions` with **Developer mode** on.

## Build from source

Requires Xcode and Rust (edition 2024).

```sh
cargo run --release -p maverick
cargo test --workspace
scripts/chrome-tests.sh   # fills the test pages in a real Chrome
```

## Release

1. Merge the version bump into `main`, and check out that commit.
2. Run `scripts/compare/compare.py --record`. It fills the same live forms with the released version and with this commit, with a stand-in for the model, submits none of them, and records the result on GitHub.
3. Push the tag. The release stops unless the comparison and the macOS checks passed for that commit.

A question that changed on purpose can be let through with `--accept "Question"`.

## Layout

- `core/`: `maverick-core` library (Chrome bridge, apply queue, form fillers, scoring, outreach, Mav, SQLite store).
- `app/`: `maverick` GPUI desktop app and CLI.
- `extension/`: Manifest V3 Chrome extension (**Maverick Bridge**).
