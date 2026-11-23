//! Fills an application form on a Lever job site and stops. It never submits.
//!
//! Lever's server sends the form already drawn, so the plan comes from the page's markup. The
//! standard fields are read from their inputs and labels. Each card of the company's own
//! questions comes with a hidden input that holds the card's template as JSON, and the
//! questions are read from that template. The equal opportunity section, the demographic
//! surveys and the marketing consent box are not read, so they stay as they are.
//!
//! The page's own scripts decide how a few fields behave, and this module follows them
//! (`/js/parseResume.js`, `/js/retrieveLocations.js` and `/js/application.js` on the job site):
//! the resume is read by Lever and its contents overwrite the contact fields that were not
//! typed in yet, and the location field searches only on a key press.

use std::time::Duration;

use serde::Deserialize;

use crate::answers::{Answer, Answers, Kind, Question, Role};
use crate::apply::{
    self, Enter, Field, FillError, Form, Problem, Report, during, expect_value, quoted, settles, text_of,
};
use crate::description::{self, Fetched};
use crate::page::{Key, Locator, Page};
use crate::text::decoded;

const FORM_WAIT: Duration = Duration::from_secs(20);
const OPTIONS_WAIT: Duration = Duration::from_secs(8);
const UPLOAD_WAIT: Duration = Duration::from_secs(30);

/// The heading Lever's `/thanks` page shows once an application went through. A posting serves
/// that page to anyone, so the markup can be read without applying; it was read from
/// `https://jobs.lever.co/palantir/6ed76ce8-4156-4b60-b120-403538bd66cd/thanks` on 2026-11-23:
/// `<h3 data-qa="msg-submit-success">Application submitted!</h3>`.
pub const SUBMITTED: &str = "[data-qa=\"msg-submit-success\"]";

/// Gives the part of the page that holds the posting's header and the form, or null when the
/// page has no form.
const FORM_PAGE: &str = r#"(() => {
    const form = document.getElementById("application-form");
    return form ? (form.closest(".content") ?? form).outerHTML : null;
})()"#;

/// The posting's address without anything a tracker or a campaign added to it.
pub fn posting_address(address: &str) -> Option<String> {
    posting(address).map(|posting| posting.address())
}

/// True for an address this module can fill.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

/// The address of a posting's application form.
pub fn form_address(address: &str) -> Option<String> {
    posting(address).map(|posting| format!("{}/apply", posting.address()))
}

/// Where a posting is on Lever's job sites.
#[derive(Debug, PartialEq)]
struct Posting<'a> {
    /// `jobs.lever.co`, or `jobs.eu.lever.co` for a company in the European region.
    host: &'a str,
    company: &'a str,
    id: &'a str,
    /// True when the address is the page that holds the form.
    on_form: bool,
}

impl Posting<'_> {
    fn address(&self) -> String {
        format!("https://{}/{}/{}", self.host, self.company, self.id)
    }
}

fn posting(address: &str) -> Option<Posting<'_>> {
    let (host, path) = address.strip_prefix("https://")?.split_once('/')?;
    if !matches!(host, "jobs.lever.co" | "jobs.eu.lever.co") {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (company, id) = (parts.next()?, parts.next()?);
    let plain = company
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte));
    let is_id = id.len() == 36 && id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
    (plain && is_id).then(|| Posting {
        host,
        company,
        id,
        on_form: parts.next() == Some("apply") && parts.next().is_none(),
    })
}

/// Fills every field it has an answer for and reports on each field, in the form's order.
/// The tab must be on a Lever posting or its form.
///
/// The standard answers go in first, the resume before the rest. A model then answers what
/// they left, from the user's facts.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let address = page
        .evaluate("location.href")
        .await
        .map_err(during("reading the tab's address"))?;
    let address = address.as_str().unwrap_or_default().to_owned();
    let found = posting(&address).ok_or_else(|| FillError::NotAPosting(address.clone()))?;
    let posting = found.address();
    if !found.on_form {
        page.navigate(&format!("{posting}/apply"))
            .await
            .map_err(during("opening the form"))?;
    }
    // The form page has no job description. Lever's postings API has it, and it also says
    // whether the posting is still listed.
    let (fetched, drawn) = tokio::join!(description::fetch(&posting), async {
        page.evaluate(FORM_PAGE)
            .await
            .map_err(during("reading the form from the page"))
    });
    let drawn = drawn?;
    let Some(html) = drawn.as_str() else {
        return Err(match fetched {
            Ok(Fetched::Closed) => FillError::Closed,
            _ => FillError::UnexpectedForm("the page has no application form".to_owned()),
        });
    };
    let mut form = form(html)?;
    if let Ok(Fetched::Open(posted)) = fetched {
        form.description = posted.text;
        if form.job.is_empty() {
            form.job = posted.title;
        }
    }
    page.wait_for(&Locator::css("#application-form"), FORM_WAIT)
        .await
        .map_err(during("waiting for the form to appear"))?;

    apply::fill_form(page, answers, form, &Lever).await
}

/// Reads the form out of the page's markup: the posting's header, and the form below it.
/// The description is not on the form's page, so it comes back empty.
pub fn form(html: &str) -> Result<Form, FillError> {
    let mut reading = Reading::default();
    for piece in Pieces::new(html) {
        reading.take(piece)?;
    }
    if !reading.saw_form {
        return Err(FillError::UnexpectedForm("the page has no application form".to_owned()));
    }
    let title = tidy(&reading.title);
    let job = match tidy(&reading.location) {
        place if place.is_empty() => title,
        place => format!("{title}, {place}"),
    };
    Ok(Form {
        job,
        description: String::new(),
        fields: reading.fields,
    })
}

/// What the walk through the page has read so far.
#[derive(Default)]
struct Reading {
    /// The elements that are open where the walk is.
    open: Vec<Open>,
    saw_form: bool,
    title: String,
    location: String,
    /// The question whose markup the walk is in.
    asked: Option<Asked>,
    /// The text of the last label outside a question. A field with no question of its own,
    /// such as the box for additional information, is named by it.
    loose_label: String,
    fields: Vec<Field>,
}

struct Open {
    name: String,
    class: String,
}

impl Open {
    fn has_class(&self, wanted: &str) -> bool {
        self.class.split_whitespace().any(|class| class == wanted)
    }
}

/// One question of the standard part of the form, while its markup is read.
struct Asked {
    /// How many elements were open outside the question. It ends when the walk is back there.
    depth: usize,
    label: String,
    marked_required: bool,
    controls: Vec<Control>,
}

/// An input, a list or a text box.
struct Control {
    name: String,
    /// `text`, `textarea`, `select`, or an input's type, such as `checkbox`.
    kind: String,
    value: String,
    required: bool,
    /// The options of a list.
    options: Vec<String>,
}

/// Fields whose names start with these are left alone. The rendered cards are read from their
/// templates instead.
const LEFT_ALONE: &[&str] = &[
    "cards[",
    "eeo[",
    "surveysResponses[",
    "consent[",
    "h-captcha-response",
    "g-recaptcha-response",
];

impl Reading {
    fn take(&mut self, piece: Piece<'_>) -> Result<(), FillError> {
        match piece {
            Piece::Start {
                name,
                attributes,
                empty,
            } => {
                let attribute = |wanted: &str| {
                    attributes
                        .iter()
                        .find(|(name, _)| name == wanted)
                        .map(|(_, value)| value.as_str())
                };
                let class = attribute("class").unwrap_or_default().to_owned();
                if name == "form" && attribute("id") == Some("application-form") {
                    self.saw_form = true;
                }
                let in_form = self.saw_form && self.inside(|open| open.name == "form");
                let is_question = class.split_whitespace().any(|class| class == "application-question");
                if in_form && is_question && self.asked.is_none() {
                    self.asked = Some(Asked {
                        depth: self.open.len(),
                        label: String::new(),
                        marked_required: false,
                        controls: Vec::new(),
                    });
                }
                if name == "span"
                    && class.split_whitespace().any(|class| class == "required")
                    && let Some(asked) = &mut self.asked
                {
                    asked.marked_required = true;
                }
                if name == "label" && self.asked.is_none() {
                    self.loose_label.clear();
                }
                if in_form && matches!(name.as_str(), "input" | "select" | "textarea") {
                    self.control(&name, &attribute)?;
                }
                if name == "option"
                    && let Some(control) = self.asked.as_mut().and_then(|asked| asked.controls.last_mut())
                    && control.kind == "select"
                {
                    // The option's text comes next. A placeholder option has no value.
                    if attribute("value").is_some_and(|value| !value.is_empty()) {
                        control.options.push(String::new());
                    }
                }
                if !empty && !is_void(&name) {
                    self.open.push(Open { name, class });
                } else if self.asked.as_ref().is_some_and(|asked| asked.depth >= self.open.len()) {
                    // A control outside any question is a question of its own.
                    self.end_question();
                }
            }
            Piece::End(name) => {
                if let Some(at) = self.open.iter().rposition(|open| open.name == name) {
                    self.open.truncate(at);
                }
                if self.asked.as_ref().is_some_and(|asked| asked.depth >= self.open.len()) {
                    self.end_question();
                }
            }
            Piece::Text(text) => self.text(&decoded(text)),
        }
        Ok(())
    }

    fn inside(&self, test: impl Fn(&Open) -> bool) -> bool {
        self.open.iter().any(test)
    }

    fn text(&mut self, text: &str) {
        let innermost = self.open.last().map(|open| open.name.as_str());
        if self.inside(|open| open.has_class("posting-header")) {
            if innermost == Some("h2") {
                self.title.push_str(text);
            }
            if self.inside(|open| open.has_class("location")) {
                self.location.push_str(text);
            }
            return;
        }
        if self.inside(|open| open.name == "option")
            && let Some(option) = self
                .asked
                .as_mut()
                .and_then(|asked| asked.controls.last_mut())
                .and_then(|control| control.options.last_mut())
        {
            option.push_str(text);
            return;
        }
        if self.inside(|open| open.name == "span" && open.has_class("required")) {
            return;
        }
        let in_label = self.inside(|open| open.has_class("application-label"));
        let in_loose_label = self.inside(|open| open.name == "label");
        match &mut self.asked {
            Some(asked) if in_label => asked.label.push_str(text),
            None if in_loose_label => self.loose_label.push_str(text),
            _ => {}
        }
    }

    fn control<'a>(&mut self, tag: &str, attribute: &impl Fn(&str) -> Option<&'a str>) -> Result<(), FillError> {
        let Some(name) = attribute("name") else {
            return Ok(());
        };
        let kind = match tag {
            "input" => attribute("type").unwrap_or("text").to_ascii_lowercase(),
            other => other.to_owned(),
        };
        if let Some(card) = name
            .strip_prefix("cards[")
            .and_then(|rest| rest.strip_suffix("][baseTemplate]"))
        {
            return self.card(card, attribute("value").unwrap_or_default());
        }
        if kind == "hidden" || LEFT_ALONE.iter().any(|start| name.starts_with(start)) {
            return Ok(());
        }
        safe(name)?;
        let control = Control {
            name: name.to_owned(),
            kind,
            value: attribute("value").unwrap_or_default().trim().to_owned(),
            required: attribute("required").is_some(),
            options: Vec::new(),
        };
        let asked = self.asked.get_or_insert_with(|| Asked {
            depth: self.open.len(),
            label: self.loose_label.clone(),
            marked_required: false,
            controls: Vec::new(),
        });
        asked.controls.push(control);
        Ok(())
    }

    /// Adds the questions of one card, read from its template.
    fn card(&mut self, id: &str, template: &str) -> Result<(), FillError> {
        #[derive(Deserialize)]
        struct Card {
            fields: Vec<Asked>,
        }
        #[derive(Deserialize)]
        struct Asked {
            #[serde(rename = "type")]
            kind: String,
            text: String,
            #[serde(default)]
            required: bool,
            #[serde(default)]
            options: Vec<Offered>,
        }
        #[derive(Deserialize)]
        struct Offered {
            text: String,
        }

        let card: Card = serde_json::from_str(template)
            .map_err(|error| FillError::UnexpectedForm(format!("the card {id:?}: {error}")))?;
        for (index, asked) in card.fields.into_iter().enumerate() {
            let path = format!("cards[{id}][field{index}]");
            safe(&path)?;
            let options = asked
                .options
                .iter()
                .map(|option| option.text.trim().to_owned())
                .collect();
            self.fields.push(Field {
                path,
                required: asked.required,
                question: Question {
                    title: tidy(&asked.text),
                    kind: kind_of(&asked.kind, options),
                    role: None,
                },
            });
        }
        Ok(())
    }

    fn end_question(&mut self) {
        let Some(asked) = self.asked.take() else { return };
        let Some(first) = asked.controls.first() else { return };
        // A question's controls that share the first one's name are its options. Pronouns
        // also has a text box under the same name, for pronouns the list lacks.
        let same: Vec<&Control> = asked
            .controls
            .iter()
            .filter(|control| control.name == first.name)
            .collect();
        let options = match first.kind.as_str() {
            "select" => first.options.iter().map(|option| tidy(option)).collect(),
            _ => same
                .iter()
                .filter(|control| matches!(control.kind.as_str(), "checkbox" | "radio"))
                .map(|control| control.value.clone())
                .collect(),
        };
        let kind = match (first.name.as_str(), first.kind.as_str()) {
            ("location", _) => Kind::Location,
            (_, "text" | "url" | "search") => Kind::Text,
            (_, "email") => Kind::Email,
            (_, "tel") => Kind::Phone,
            (_, "textarea") => Kind::LongText,
            (_, "file") => Kind::File,
            (_, "select") => kind_of("dropdown", options),
            (_, "radio") => kind_of("multiple-choice", options),
            (_, "checkbox") => kind_of("multiple-select", options),
            (_, other) => Kind::Unsupported(other.to_owned()),
        };
        let (kind, role) = match first.name.as_str() {
            "name" => (kind, Some(Role::Name)),
            "email" => (Kind::Email, None),
            "phone" => (Kind::Phone, None),
            "resume" => (kind, Some(Role::Resume)),
            _ => (kind, None),
        };
        self.fields.push(Field {
            path: first.name.clone(),
            required: asked.marked_required || same.iter().any(|control| control.required),
            question: Question {
                title: tidy(&asked.label),
                kind,
                role,
            },
        });
    }
}

/// The kind of field for one of Lever's question types.
fn kind_of(lever: &str, options: Vec<String>) -> Kind {
    match lever {
        "text" => Kind::Text,
        "textarea" => Kind::LongText,
        "dropdown" | "multiple-choice" if is_yes_or_no(&options) => Kind::YesNo,
        "dropdown" | "multiple-choice" => Kind::Choice { options },
        "multiple-select" => Kind::Choices { options },
        other => Kind::Unsupported(other.to_owned()),
    }
}

/// Lever has no yes or no question. It offers the two words as options.
fn is_yes_or_no(options: &[String]) -> bool {
    let mut words: Vec<String> = options.iter().map(|option| option.to_lowercase()).collect();
    words.sort();
    words == ["no", "yes"]
}

/// A field's name goes into selectors between double quotes, so it must not end them.
fn safe(name: &str) -> Result<(), FillError> {
    let plain = !name.is_empty() && !name.chars().any(|c| c == '"' || c == '\\' || c.is_control());
    if plain {
        Ok(())
    } else {
        Err(FillError::UnexpectedForm(format!("the field name {name:?}")))
    }
}

/// Text with its runs of space collapsed.
fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "source"
            | "track"
            | "wbr"
    )
}

/// One piece of HTML.
#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Start {
        name: String,
        attributes: Vec<(String, String)>,
        /// True for a tag closed in itself, such as `<input />`.
        empty: bool,
    },
    End(String),
    /// Text as written, with its character references.
    Text(&'a str),
}

/// The pieces of an HTML text in order. Comments go, and so does the content of scripts,
/// styles and text boxes.
struct Pieces<'a> {
    rest: &'a str,
}

impl<'a> Pieces<'a> {
    fn new(html: &'a str) -> Self {
        Self { rest: html }
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let open = self.rest.find('<').unwrap_or(self.rest.len());
            if open > 0 {
                let text = &self.rest[..open];
                self.rest = &self.rest[open..];
                return Some(Piece::Text(text));
            }
            if let Some(comment) = self.rest.strip_prefix("<!--") {
                self.rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
                continue;
            }
            if self.rest.starts_with("<!") || self.rest.starts_with("<?") {
                self.rest = self.rest.find('>').map_or("", |end| &self.rest[end + 1..]);
                continue;
            }
            if let Some(after) = self.rest.strip_prefix("</") {
                let end = after.find('>').unwrap_or(after.len());
                let name = after[..end].trim().to_ascii_lowercase();
                self.rest = after.get(end + 1..).unwrap_or_default();
                return Some(Piece::End(name));
            }
            let Some((piece, rest)) = start_tag(&self.rest[1..]) else {
                // A `<` that starts no tag is text.
                let text = &self.rest[..1];
                self.rest = &self.rest[1..];
                return Some(Piece::Text(text));
            };
            self.rest = rest;
            if let Piece::Start { name, empty: false, .. } = &piece
                && matches!(name.as_str(), "script" | "style" | "textarea")
            {
                let end = format!("</{name}");
                let at = self.rest.to_ascii_lowercase().find(&end).unwrap_or(self.rest.len());
                self.rest = &self.rest[at..];
            }
            return Some(piece);
        }
    }
}

/// Reads a start tag from just after its `<`, and returns it with the text after its `>`.
fn start_tag(html: &str) -> Option<(Piece<'_>, &str)> {
    let name_end = html
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(html.len());
    if name_end == 0 || !html.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let name = html[..name_end].to_ascii_lowercase();
    let mut rest = &html[name_end..];
    let mut attributes = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("/>") {
            return Some((
                Piece::Start {
                    name,
                    attributes,
                    empty: true,
                },
                after,
            ));
        }
        if let Some(after) = rest.strip_prefix('>') {
            return Some((
                Piece::Start {
                    name,
                    attributes,
                    empty: false,
                },
                after,
            ));
        }
        if rest.is_empty() {
            return None;
        }
        if let Some(after) = rest.strip_prefix('/') {
            rest = after;
            continue;
        }
        let key_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '=' | '>' | '/'))
            .unwrap_or(rest.len());
        let key = rest[..key_end].to_ascii_lowercase();
        rest = rest[key_end..].trim_start();
        let value = match rest.strip_prefix('=') {
            None => String::new(),
            Some(after) => {
                let after = after.trim_start();
                let (value, left) = match after.chars().next() {
                    Some(quote @ ('"' | '\'')) => {
                        let inner = &after[1..];
                        let end = inner.find(quote)?;
                        (&inner[..end], &inner[end + 1..])
                    }
                    _ => {
                        let end = after
                            .find(|c: char| c.is_whitespace() || c == '>')
                            .unwrap_or(after.len());
                        (&after[..end], &after[end..])
                    }
                };
                rest = left;
                decoded(value)
            }
        };
        attributes.push((key, value));
    }
}

/// How answers go into a Lever form.
struct Lever;

impl Enter for Lever {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        enter(page, field, answer).await
    }
}

/// Enters one answer and returns what the field shows afterwards.
///
/// An option that is already chosen and a file that is already attached are left alone, and a
/// text field takes the same text again. So a second fill changes nothing.
async fn enter(page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
    let path = &field.path;
    match (answer, &field.question.kind) {
        (Answer::Text(text), Kind::Location) => locate(page, path, text).await,
        (Answer::Text(text), _) => {
            let input = control(path);
            page.fill(&input, text).await?;
            expect_value(page, &input, text).await
        }
        (Answer::YesNo(yes), _) => {
            let word = if *yes { "yes" } else { "no" };
            choose(page, path, &format!("text.toLowerCase() === {}", quoted(word))).await
        }
        (Answer::Choice(wanted), _) => choose(page, path, &format!("text === {}", quoted(wanted))).await,
        (Answer::Choices(options), _) => {
            for wanted in options {
                tick(page, path, wanted).await?;
            }
            Ok(options.join(", "))
        }
        (Answer::File(file), _) => attach(page, path, file).await,
        (Answer::Date(_), _) => Err(Problem::Mismatch("Lever forms have no date fields")),
    }
}

/// The first of the form's controls with this name.
fn control(path: &str) -> Locator {
    Locator::css(&format!("#application-form [name=\"{path}\"]"))
}

/// All of the form's controls with this name, as a JavaScript array.
fn controls(path: &str) -> String {
    format!(
        "[...document.querySelectorAll({})]",
        quoted(&format!("#application-form [name=\"{path}\"]"))
    )
}

/// Searches Lever's places for the location and picks the first place in the same city.
///
/// Lever names places its own way, such as `Springfield, IL, USA` for `Springfield, Illinois`,
/// and lists the best match for the whole text first.
async fn locate(page: &Page, path: &str, text: &str) -> Result<String, Problem> {
    let input = control(path);
    let value = format!("(({})?.value ?? '')", input.as_script());
    let chosen = "((document.getElementById('selected-location')?.value ?? '') !== '')";
    let city = text.split(',').next().unwrap_or(text).trim().to_lowercase();
    let in_city = |subject: &str| format!("{subject}.trim().toLowerCase().startsWith({})", quoted(&city));
    if page.evaluate(&format!("{chosen} && {}", in_city(&value))).await? == true {
        return Ok(page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned());
    }
    page.fill(&input, text).await?;
    // The page searches when a key goes down in the field, and typed text sends no key.
    // Escape is a key the field's handler treats as typing.
    page.press(Key::Escape).await?;
    let place = Locator::script(
        format!("a place in {city:?}"),
        format!(
            "[...document.querySelectorAll('.dropdown-location')]\
             .find((place) => {}) ?? null",
            in_city("place.textContent")
        ),
    );
    if let Err(error) = page.wait_for(&place, OPTIONS_WAIT).await {
        let closest = text_of(page, &Locator::css(".dropdown-location")).await?;
        return Err(if closest.is_empty() {
            Problem::Page(error)
        } else {
            Problem::Shows(format!("{closest} as the closest place"))
        });
    }
    let offered = text_of(page, &place).await?;
    page.click(&place).await?;
    if settles(page, &format!("{chosen} && {value}.trim() === {}", quoted(&offered))).await? {
        Ok(offered)
    } else {
        Err(Problem::Shows(
            page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned(),
        ))
    }
}

/// Chooses the option that passes `wanted`, from a list or from round buttons, unless it is
/// chosen already. Returns the option as the form spells it. `wanted` is a JavaScript test on
/// `text`, an option's text.
async fn choose(page: &Page, path: &str, wanted: &str) -> Result<String, Problem> {
    // A plain list is set as the page's own code would set it. No click can open it.
    let picked = page
        .evaluate(&format!(
            r#"(() => {{
                const list = {controls}.find((control) => control.tagName === "SELECT");
                if (!list) return {{ list: false }};
                const option = [...list.options].find((option) => {{
                    const text = option.textContent.trim();
                    return option.value !== "" && ({wanted});
                }});
                if (!option) return {{ list: true, missing: true }};
                if (!option.selected) {{
                    list.value = option.value;
                    list.dispatchEvent(new Event("input", {{ bubbles: true }}));
                    list.dispatchEvent(new Event("change", {{ bubbles: true }}));
                }}
                return {{ list: true, shown: list.selectedOptions[0]?.textContent.trim() ?? "" }};
            }})()"#,
            controls = controls(path),
        ))
        .await?;
    if picked["list"] == true {
        return match picked["shown"].as_str() {
            Some(shown) => Ok(shown.to_owned()),
            None => Err(Problem::Mismatch("the list has no such option")),
        };
    }
    let button = option(path, wanted);
    let checked = format!("(({})?.checked) === true", button.as_script());
    if page.evaluate(&checked).await? != true {
        page.click(&label_of(&button, path)).await?;
    }
    if settles(page, &checked).await? {
        let value = page
            .evaluate(&format!("({})?.value.trim()", button.as_script()))
            .await?;
        Ok(value.as_str().unwrap_or_default().to_owned())
    } else {
        Err(Problem::Mismatch("the option did not stay chosen"))
    }
}

/// Ticks the check box with this option, unless it is ticked already.
async fn tick(page: &Page, path: &str, wanted: &str) -> Result<(), Problem> {
    let ticked_box = option(path, &format!("text === {}", quoted(wanted)));
    let ticked = format!("(({})?.checked) === true", ticked_box.as_script());
    if page.evaluate(&ticked).await? != true {
        page.click(&label_of(&ticked_box, path)).await?;
    }
    if settles(page, &ticked).await? {
        Ok(())
    } else {
        Err(Problem::Mismatch("the option did not stay ticked"))
    }
}

/// The round button or check box whose value passes `wanted`, a JavaScript test on `text`.
fn option(path: &str, wanted: &str) -> Locator {
    Locator::script(
        format!("an option of {path}"),
        format!(
            "{}.find((control) => {{ const text = control.value.trim(); \
             return control.type !== 'text' && ({wanted}); }}) ?? null",
            controls(path)
        ),
    )
}

/// The label around a control, which is what the page shows for it.
fn label_of(control: &Locator, path: &str) -> Locator {
    Locator::script(
        format!("the label of an option of {path}"),
        format!("({})?.closest('label') ?? null", control.as_script()),
    )
}

/// Attaches a file, unless the field holds it already. For the resume, it then waits until
/// Lever has read the file, because Lever fills the contact fields from it.
async fn attach(page: &Page, path: &str, file: &std::path::Path) -> Result<String, Problem> {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let input = Locator::css(&format!("#application-form input[type=\"file\"][name=\"{path}\"]"));
    // The page shows the file's name beside the input once it has the file.
    let attached = Locator::script(
        format!("the name of the file in {path}"),
        format!(
            "({})?.parentElement?.querySelector('.filename') ?? null",
            input.as_script()
        ),
    );
    let before = text_of(page, &attached).await?;
    if before == name {
        return Ok(name);
    }
    if !before.is_empty() {
        return Err(Problem::Shows(before));
    }
    page.upload(&input, &[file]).await?;
    let shown = |selector: &str| {
        format!(
            "(() => {{ const shown = document.querySelector({}); return !!shown && getComputedStyle(shown).display !== 'none'; }})()",
            quoted(selector)
        )
    };
    let done = Locator::script(
        format!("the uploaded file {name}"),
        format!(
            "(({attached})?.textContent.trim() === {name} && !{reading}) ? document.body : null",
            attached = attached.as_script(),
            name = quoted(&name),
            reading = shown(".resume-upload-working"),
        ),
    );
    page.wait_for(&done, UPLOAD_WAIT).await?;
    if page.evaluate(&shown(".resume-upload-oversize")).await? == true {
        return Err(Problem::Mismatch("Lever says the file is too large"));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "8befaec7-bb9f-4cf3-a48c-46b5e3886bf3";

    #[test]
    fn a_posting_address_is_recognized_with_or_without_the_form() {
        let posting = format!("https://jobs.lever.co/zoox/{ID}");
        assert_eq!(posting_address(&posting).as_deref(), Some(posting.as_str()));
        assert_eq!(form_address(&posting), Some(format!("{posting}/apply")));
        assert!(!super::posting(&posting).unwrap().on_form);
        let form = format!("{posting}/apply?lever-source=LinkedIn&utm_source=x#top");
        assert!(super::posting(&form).unwrap().on_form);
        assert_eq!(posting_address(&form).as_deref(), Some(posting.as_str()));
        assert_eq!(form_address(&form), Some(format!("{posting}/apply")));
        // The page after a submission belongs to the posting, and it is not the form.
        let thanks = format!("{posting}/thanks");
        assert!(!super::posting(&thanks).unwrap().on_form);
        assert_eq!(posting_address(&thanks).as_deref(), Some(posting.as_str()));
        let eu = format!("https://jobs.eu.lever.co/leverdemo/{ID}/apply");
        assert_eq!(
            posting_address(&eu),
            Some(format!("https://jobs.eu.lever.co/leverdemo/{ID}"))
        );
    }

    #[test]
    fn an_address_that_is_no_posting_is_not_recognized() {
        for address in [
            "https://jobs.lever.co/zoox".to_owned(),
            "https://jobs.lever.co/zoox?team=Software".to_owned(),
            "https://jobs.lever.co/zoox/not-an-id/apply".to_owned(),
            format!("https://jobs.xx.lever.co/zoox/{ID}"),
            format!("https://api.lever.co/v0/postings/zoox/{ID}"),
            format!("https://jobs.lever.co.example.com/zoox/{ID}"),
            format!("https://jobs.lever.co/zo\"ox/{ID}"),
            format!("http://jobs.lever.co/zoox/{ID}"),
            format!("https://example.com/zoox/{ID}"),
        ] {
            assert!(!is_posting(&address), "{address}");
        }
    }

    fn field(path: &str, required: bool, title: &str, kind: Kind, role: Option<Role>) -> Field {
        Field {
            path: path.into(),
            required,
            question: Question {
                title: title.into(),
                kind,
                role,
            },
        }
    }

    fn options(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|&label| label.to_owned()).collect()
    }

    fn pronouns() -> Field {
        field(
            "pronouns",
            false,
            "Pronouns",
            Kind::Choices {
                options: options(&[
                    "He/him",
                    "She/her",
                    "They/them",
                    "Xe/xem",
                    "Ze/hir",
                    "Ey/em",
                    "Hir/hir",
                    "Fae/faer",
                    "Hu/hu",
                    "Use name only",
                ]),
            },
            None,
        )
    }

    /// A real form with cards of text, essays, a list and check boxes, and the equal
    /// opportunity section, which is left out.
    #[test]
    fn a_form_with_one_card_and_the_equal_opportunity_section_is_read() {
        let form = form(include_str!("../tests/lever/zoox.html")).unwrap();
        assert_eq!(form.job, "Administrative Business Partner, Product, Foster City, CA");
        assert_eq!(form.description, "");
        let card = "cards[c62ec44a-0482-4f8f-9630-94a6aac1e3c3]";
        assert_eq!(
            form.fields,
            vec![
                field("resume", true, "Resume/CV", Kind::File, Some(Role::Resume)),
                field("name", true, "Full name", Kind::Text, Some(Role::Name)),
                pronouns(),
                field("email", true, "Email", Kind::Email, None),
                field("phone", true, "Phone", Kind::Phone, None),
                field("location", false, "Current location", Kind::Location, None),
                field("org", false, "Current company", Kind::Text, None),
                field("urls[LinkedIn]", false, "LinkedIn URL", Kind::Text, None),
                field("urls[Other]", false, "Other website", Kind::Text, None),
                field(
                    &format!("{card}[field0]"),
                    false,
                    "What is your preferred first name and last name? If your legal first and last name is \
                     your preferred name, you do not need to respond.",
                    Kind::LongText,
                    None
                ),
                field(
                    &format!("{card}[field1]"),
                    true,
                    "Export Control and Compliance: For the sole purpose of determining export licensing \
                     requirements, please list any countries of which you are a citizen or legal permanent \
                     resident, and when you obtained such status.",
                    Kind::LongText,
                    None
                ),
                field(
                    &format!("{card}[field2]"),
                    true,
                    "Sponsorship: Do you require sponsorship, or will you require sponsorship in the future \
                     for employment authorization in the United States?",
                    Kind::YesNo,
                    None
                ),
                field(
                    &format!("{card}[field3]"),
                    true,
                    "How did you hear about us?",
                    Kind::Choices {
                        options: options(&[
                            "Zoox Ads / Social Media",
                            "LinkedIn",
                            "Event, Media Interview, or other PR",
                            "Recruiter Outreach",
                            "Employee Referral",
                        ])
                    },
                    None
                ),
                field(
                    &format!("{card}[field4]"),
                    false,
                    "If you attended an on-campus or virtual event, which did you attend?",
                    Kind::Text,
                    None
                ),
            ]
        );
    }

    /// A real form with many cards of round buttons and lists, and the box for additional information.
    #[test]
    fn a_form_with_many_cards_and_additional_information_is_read() {
        let form = form(include_str!("../tests/lever/palantir.html")).unwrap();
        assert_eq!(form.job, "Administrative Business Partner, Singapore, Singapore");
        let titles: Vec<(&str, &Kind, bool)> = form
            .fields
            .iter()
            .map(|field| (field.question.title.as_str(), &field.question.kind, field.required))
            .collect();
        let yes_no = &Kind::YesNo;
        assert_eq!(
            titles[..10].iter().map(|(title, ..)| *title).collect::<Vec<_>>(),
            [
                "Resume/CV",
                "Full name",
                "Email",
                "Phone",
                "Current location",
                "Current company",
                "LinkedIn URL",
                "GitHub URL",
                "Portfolio URL",
                "Language Skill(s) (Check all that apply)",
            ]
        );
        assert!(titles.contains(&("Are you a Singapore citizen?", yes_no, true)));
        let consent = form
            .fields
            .iter()
            .find(|field| field.question.title.starts_with("As part of our interview process"))
            .unwrap();
        assert_eq!(
            consent.question.kind,
            Kind::Choice {
                options: options(&["Yes, I consent", "No, I do not consent"])
            }
        );
        let university = form
            .fields
            .iter()
            .find(|field| field.question.title.starts_with("Which university"))
            .unwrap();
        assert_eq!(university.path, "cards[3da58b41-acf5-40a1-945e-c7f047ef8050][field0]");
        assert!(matches!(&university.question.kind, Kind::Choice { options } if options[0] == "Aalborg University"));
        assert_eq!(
            form.fields.last(),
            Some(&field(
                "comments",
                false,
                "Additional information",
                Kind::LongText,
                None
            ))
        );
        assert_eq!(form.fields.len(), 22);
    }

    /// A real form whose demographic surveys are cards of their own. They are left out.
    #[test]
    fn the_demographic_surveys_are_left_out() {
        let form = form(include_str!("../tests/lever/spotify.html")).unwrap();
        let paths: Vec<&str> = form.fields.iter().map(|field| field.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "resume",
                "name",
                "pronouns",
                "email",
                "phone",
                "location",
                "org",
                "urls[LinkedIn]",
                "urls[GitHub]",
                "urls[Portfolio]",
                "urls[Other]",
                "cards[92a51f92-d683-4f7b-be57-e25376f60abe][field0]",
                "cards[c19667d4-9d0f-4f5a-8872-c66c6910973c][field0]",
                "cards[c19667d4-9d0f-4f5a-8872-c66c6910973c][field1]",
            ]
        );
        assert_eq!(form.fields[2], pronouns());
    }

    /// A real form on the European host, with a university picker Maverick cannot fill and
    /// a link field whose name has a space in it.
    #[test]
    fn a_form_on_the_european_host_is_read() {
        let form = form(include_str!("../tests/lever/leverdemo_eu.html")).unwrap();
        assert_eq!(form.job, "Product Manager, London, United Kingdom");
        let find = |path: &str| form.fields.iter().find(|field| field.path == path).unwrap();
        assert!(find("org").required, "this company asks for the current company");
        assert_eq!(find("urls[Video Link ]").question.title, "Video Link URL");
        let card = "cards[ed2f0ff9-cec5-4f26-bede-938256387e07]";
        assert_eq!(
            find(&format!("{card}[field1]")).question.kind,
            Kind::Unsupported("university".into())
        );
        assert_eq!(
            find(&format!("{card}[field0]")).question.kind,
            Kind::Choices {
                options: options(&["Yes", "No"])
            }
        );
        assert_eq!(
            find("cards[fbece93c-fb98-43ad-ab60-51ad2a1e7a53][field0]").question,
            Question {
                title: "Have you been convicted of a moving violation in the past 5 years?".into(),
                kind: Kind::YesNo,
                role: None,
            }
        );
        assert!(
            !form
                .fields
                .iter()
                .any(|field| field.path.starts_with("eeo[") || field.path.starts_with("consent["))
        );
    }

    #[test]
    fn a_page_without_a_readable_form_is_refused() {
        assert!(matches!(form("<p>Sorry</p>"), Err(FillError::UnexpectedForm(_))));
        let broken =
            r#"<form id="application-form"><input type="hidden" name="cards[a][baseTemplate]" value="{"></form>"#;
        assert!(matches!(form(broken), Err(FillError::UnexpectedForm(_))));
        let hostile = r#"<form id="application-form"><ul><li class="application-question">
            <input type="text" name='a"] , body [x="'></li></ul></form>"#;
        assert!(matches!(form(hostile), Err(FillError::UnexpectedForm(_))));
    }

    #[test]
    fn tags_are_read_with_their_attributes_and_raw_text_is_skipped() {
        let pieces: Vec<Piece<'_>> = Pieces::new(
            r#"a<!-- <b> --><input type=text value="x &amp; y > z" required/><script>if (a<b) {}</script>"#,
        )
        .collect();
        assert_eq!(
            pieces,
            vec![
                Piece::Text("a"),
                Piece::Start {
                    name: "input".into(),
                    attributes: vec![
                        ("type".into(), "text".into()),
                        ("value".into(), "x & y > z".into()),
                        ("required".into(), String::new()),
                    ],
                    empty: true,
                },
                Piece::Start {
                    name: "script".into(),
                    attributes: vec![],
                    empty: false,
                },
                Piece::End("script".into()),
            ]
        );
    }
}
