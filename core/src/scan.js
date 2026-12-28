(() => {
    const registry = Object.create(null);
    window.__maverickElements = registry;
    // Never reuse an earlier field's locator for a different element after a redraw.
    const ids = window.__maverickIds ??= { nodes: new WeakMap(), seq: 0 };
    const register = (prefix, el) => {
        if (!ids.nodes.has(el)) ids.nodes.set(el, ++ids.seq);
        const id = prefix + ids.nodes.get(el);
        registry[id] = el;
        return id;
    };
    const regField = (el) => register("f", el);
    let buttonSeq = 0;
    const regButton = (el) => { const id = `b${++buttonSeq}`; registry[id] = el; return id; };
    const regOpt = (el) => register("o", el);

    const clean = (s) => (s ?? "").replace(/\s+/g, " ").trim();
    const isPlaceholderOption = (text, value) => {
        const shown = clean(text).toLowerCase();
        if (!shown) return true;
        // "-- No answer --" and "–Select–" are placeholders whatever value the option carries.
        const t = shown.replace(/^[\s\-\u2013\u2014.([]+|[\s\-\u2013\u2014.)\]]+$/g, "");
        if (!t) return true;
        if (t !== shown && /^(select|choose|please (select|choose)|pick|no (answer|selection)|none)\b/.test(t)) return true;
        const noValue = !value || /^no[_ -]?(selection|answer)$|no_selection/i.test(value);
        return noValue && /^(select|choose|please (select|choose)|no (answer|selection)|none)\b/.test(t);
    };
    const GENERIC_FILE = /^(file[-_ ]?(input|upload)?|upload( (a )?file)?|choose( a)? file|browse|attach(ment)?s?|no file (selected|chosen)|or|dropbox|google drive|onedrive|enter manually|paste|attach resume\/cv|(or )?drag (and|&) drop.*)$/i;
    const isGenericFileText = (text) => GENERIC_FILE.test(clean(text).replace(/\*+$/, "").trim());
    const isVisible = (el) => {
        if (!el || el.nodeType !== 1) return false;
        // Select2 hides the real list and draws its own beside it.
        if (el.classList.contains("select2-hidden-accessible")) return isVisible(el.parentElement?.querySelector(".select2-container"));
        if (el.closest?.('[hidden], [aria-hidden="true"]')) return false;
        const win = el.ownerDocument?.defaultView ?? window;
        const style = win.getComputedStyle(el);
        if (style.display === "none" || style.visibility === "hidden" || style.opacity === "0") return false;
        const rect = el.getBoundingClientRect();
        return rect.width > 0 && rect.height > 0;
    };
    const isFileUsable = (el) => {
        if (el.disabled) return false;
        if (isVisible(el)) return true;
        const root = el.getRootNode();
        if (el.id) {
            const lbl = root.querySelector?.(`label[for="${CSS.escape(el.id)}"]`);
            if (lbl && isVisible(lbl)) return true;
        }
        const wrap = el.closest?.("label") ?? el.parentElement;
        return !!wrap && isVisible(wrap);
    };
    // A site that draws its own radio button or check box hides the real one beside a label.
    // A list drawn over a real input hides that input once it shows a choice.
    const listBox = (el) => el.getAttribute("role") === "combobox" ? el.closest('.select__control, [class*="-control"]') : null;
    const isChoiceUsable = (el) => isVisible(el) || [...(el.labels ?? [])].some(isVisible);
    // Leaves out what the page keeps hidden inside a label, such as "No location found", unless the
    // label is hidden as a whole.
    const textWithoutControls = (root) => {
        const shown = !!root.getClientRects?.().length;
        const read = (node) => {
            if (node.nodeType === 3) return node.nodeValue;
            if (node.nodeType !== 1 || node.matches("input, select, textarea, button, script, style, .select2-container, .eeo-option-description")) return "";
            if (node.tagName === "BR") return " ";
            if (shown && !node.getClientRects().length && getComputedStyle(node).display !== "contents") return " ";
            const inline = getComputedStyle(node).display.startsWith("inline");
            const text = [...node.childNodes].map(read).join("");
            return inline ? text : ` ${text} `;
        };
        return clean([...root.childNodes].map(read).join(""));
    };
    const parentOf = (el) => el.parentElement ?? el.getRootNode().host ?? null;
    const commonParent = (nodes) => {
        let parent = nodes[0] && parentOf(nodes[0]);
        const holds = (node) => !!node && (parent.contains(node) || holds(node.getRootNode().host));
        while (parent && !nodes.every(holds)) parent = parentOf(parent);
        return parent;
    };
    const CONTROLS = "input:not([type=hidden]), select, textarea, [contenteditable=true], [role=combobox], [role=radiogroup], button[aria-pressed]";
    const isShownControl = (el) => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== "hidden";
    // The words above a group of choices or an upload, which belong to no other control.
    const wordsBefore = (nodes) => {
        const mine = (el) => nodes.some((node) => node === el || node.contains(el) || el.contains(node));
        const optionLabels = nodes.flatMap((node) => [...(node.labels ?? []), node.closest("label")]).filter(Boolean);
        let parent = commonParent(nodes);
        for (let depth = 0; depth < 7 && parent && parent !== document.body; depth += 1, parent = parentOf(parent)) {
            if (parent.shadowRoot?.contains(nodes[0])) nodes = [parent];
            if ([...parent.querySelectorAll(CONTROLS)].some((el) => !mine(el) && isShownControl(el)
                && !(nodes[0].type === "checkbox" && el.type === "checkbox" && !el.name))) break;
            let words = "";
            const read = (node) => {
                if (nodes.includes(node)) return true;
                if (node.nodeType === 3) { words += node.nodeValue; return false; }
                if (node.nodeType !== 1 || node.matches("button, script, style") || optionLabels.includes(node) && !node.contains(nodes[0])) return false;
                if (!node.getClientRects().length && getComputedStyle(node).display !== "contents") return false;
                for (const child of node.childNodes) if (read(child)) return true;
                if (!getComputedStyle(node).display.startsWith("inline")) words += " ";
                return false;
            };
            read(parent);
            if (/[a-z0-9]/i.test(words)) return clean(words).slice(0, 400);
        }
        return "";
    };
    // The heading of the question a control sits in, where the application system marks one. It
    // belongs to the first control under it. A second one, such as "Other", asks something else.
    const headingOf = (el) => {
        const holder = el.closest?.("[data-field-path], .application-question");
        const first = [...(holder?.querySelectorAll(CONTROLS) ?? [])].find((other) => isShownControl(other) || other.type === "file"
            || other.classList.contains("select2-hidden-accessible"));
        if (first && first !== el && !first.contains(el)) return null;
        const path = el.closest?.("[data-field-path]");
        if (path) return path.querySelector(`label[for="${CSS.escape(path.dataset.fieldPath)}"]`);
        const upload = el.closest?.('[role="group"][aria-labelledby]');
        if (upload?.querySelector('input[type="file"]')) return document.getElementById(upload.getAttribute("aria-labelledby"));
        const row = el.closest?.(".application-question");
        return row ? row.querySelector(".application-label .text") ?? row.querySelector(".application-label") : null;
    };
    const MARKED = /(^|[\s_-])required([\s_-]|$)/i;
    const isMarked = (heading) => !!heading && (MARKED.test(String(heading.className)) || !!heading.querySelector(".required"));
    const labelOf = (el) => {
        const root = el.getRootNode();
        const doc = el.ownerDocument ?? document;
        const heading = ["radio", "checkbox"].includes(el.type) ? null : headingOf(el);
        if (heading && !heading.contains(el)) {
            const text = textWithoutControls(heading);
            if (text) return text;
        }
        const byIds = el.getAttribute?.("aria-labelledby");
        if (byIds) {
            const parts = byIds.split(/\s+/).map((id) => {
                const node = root.getElementById?.(id) ?? doc.getElementById?.(id);
                return node ? textWithoutControls(node) : "";
            }).filter(Boolean);
            if (parts.length) return parts.join(" ");
        }
        const aria = clean(el.getAttribute?.("aria-label"));
        if (aria) return aria;
        if (el.id) {
            const lbl = root.querySelector?.(`label[for="${CSS.escape(el.id)}"]`)
                ?? doc.querySelector?.(`label[for="${CSS.escape(el.id)}"]`);
            if (lbl) {
                const text = textWithoutControls(lbl);
                if (text) return text;
            }
        }
        const wrapping = el.closest?.("label");
        if (wrapping) {
            const text = textWithoutControls(wrapping);
            if (text) return text;
        }
        const above = wordsBefore([el]);
        if (above) return above;
        let parent = el.parentElement;
        for (let depth = 0; depth < 3 && parent; depth += 1, parent = parent.parentElement) {
            const candidate = parent.querySelector?.("label, legend, [class*='label']");
            if (candidate && !candidate.contains(el)) {
                const text = textWithoutControls(candidate);
                if (text && text.length < 180) return text;
            }
        }
        return clean(el.getAttribute?.("placeholder") || el.getAttribute?.("title") || el.name || el.id || "");
    };
    // A file input often names itself "file-input" while the question sits in plain text above it.
    const fileLabelOf = (el) => {
        const direct = labelOf(el);
        if (direct && !isGenericFileText(direct)) return direct;
        const above = wordsBefore([el]);
        if (above && !isGenericFileText(above)) return above;
        let parent = el.parentElement;
        for (let depth = 0; depth < 6 && parent; depth += 1, parent = parent.parentElement) {
            if (parent.querySelectorAll('input[type="file"]').length > 1) break;
            const line = (parent.innerText ?? "").split("\n").map(clean)
                .find((text) => text && text.length < 80 && !isGenericFileText(text));
            if (line) return line;
        }
        return direct;
    };
    const stripRequiredMark = (label) => {
        const hasStar = /[*\u2731]\s*$/.test(label) || /\(required\)\s*$/i.test(label);
        const text = label.replace(/([*\u2731]|\(required\))\s*$/i, "").trim();
        return { text, hasStar };
    };
    const sectionOf = (el) => {
        const fieldset = el.closest?.("fieldset");
        const legend = fieldset?.querySelector?.(":scope > legend");
        if (legend) {
            const text = clean(legend.textContent);
            if (text) return text;
        }
        let node = el.closest?.("section, fieldset, form, div") ?? el.parentElement;
        for (let depth = 0; depth < 5 && node; depth += 1, node = node.parentElement) {
            const heading = node.querySelector?.(":scope > h1, :scope > h2, :scope > h3, :scope > h4");
            if (heading && !heading.contains(el)) {
                const text = clean(heading.textContent);
                if (text && text.length < 100) return text;
            }
        }
        return "";
    };

    const allElements = [];
    const iframeUrls = [];
    const formIframes = [];
    // Browser extensions draw beside the page's body, and Oracle's assistant beside the form.
    const beside = [...document.documentElement.children].filter((el) => !["HEAD", "BODY"].includes(el.tagName))
        .concat([...document.querySelectorAll("ai-assistant-container")]);
    const walk = (root) => {
        if (!root) return;
        const nodes = root.querySelectorAll ? root.querySelectorAll("*") : [];
        for (const el of nodes) {
            if (beside.some((other) => other.contains(el))) continue;
            allElements.push(el);
            if (el.tagName === "IFRAME") {
                const src = el.getAttribute("src");
                let resolved = null;
                if (src) {
                    try { resolved = new URL(src, el.ownerDocument.baseURI).href; } catch {}
                    if (resolved) iframeUrls.push(resolved);
                }
                let accessible = false;
                try {
                    if (el.contentDocument) {
                        accessible = true;
                        walk(el.contentDocument);
                    }
                } catch {}
                if (!accessible && resolved && /^https?:\/\//i.test(resolved) && isVisible(el)) {
                    const rect = el.getBoundingClientRect();
                    if (rect.width >= 300 && rect.height >= 200) formIframes.push(resolved);
                }
            }
            if (el.shadowRoot) walk(el.shadowRoot);
        }
    };
    walk(document);

    const fields = [];
    const seenRadioKeys = new Set();
    const seenCheckboxGroups = new Set();
    const radioGroups = new Map();
    const handledNodes = new Set();
    // The page's own controls behind each field, by the field's id.
    const controlsOf = new Map();

    // First pass: collect native radio buttons by name/root so they stay in DOM order.
    for (const el of allElements) {
        if (el.tagName === "INPUT" && el.type === "radio" && !el.disabled) {
            if (!isChoiceUsable(el)) continue;
            const key = el.name ? `${el.name}` : `unnamed:${fields.length}`;
            if (!radioGroups.has(key)) radioGroups.set(key, []);
            radioGroups.get(key).push(el);
        }
    }

    // A choice drawn as a button says its name inside, and a label near it belongs to the question.
    const choiceOf = (el) => {
        const named = el.tagName === "INPUT" || el.getAttribute("aria-label") || el.getAttribute("aria-labelledby");
        return named ? labelOf(el) : clean(el.textContent) || labelOf(el);
    };
    // What a group of choices asks. The words of its first choice are never the question.
    const questionOver = (groupEl, choices) => {
        const legend = groupEl?.querySelector?.(":scope > legend")
            ?? [...(groupEl?.querySelectorAll?.(":scope > label") ?? [])].find((label) => !label.control)
            ?? headingOf(choices[0]);
        const named = groupEl?.getAttribute?.("aria-labelledby") ? labelOf(groupEl) : groupEl?.getAttribute?.("aria-label");
        return clean((legend ? textWithoutControls(legend) : "") || named || wordsBefore(choices) || (groupEl ? labelOf(groupEl) : ""));
    };
    const pushRadioGroup = (groupEl, radios) => {
        const rawLabel = questionOver(groupEl, radios);
        const { text: label, hasStar } = stripRequiredMark(rawLabel);
        const options = radios.map((r) => ({
            label: stripRequiredMark(choiceOf(r)).text || clean(r.value),
            value: r.value ?? "",
            id: regOpt(r),
        }));
        const checked = radios.find((r) => r.checked || [r.getAttribute("aria-checked"), r.getAttribute("aria-pressed")].includes("true"));
        const required = hasStar || groupEl?.getAttribute?.("aria-required") === "true" || isMarked(headingOf(radios[0]))
            || radios.some((r) => r.required || r.getAttribute("aria-required") === "true");
        fields.push({
            id: regField(groupEl ?? radios[0]),
            widget: "radio",
            label,
            section: sectionOf(groupEl ?? radios[0]),
            required,
            held: !!checked,
            value: checked ? (choiceOf(checked) || checked.value || "") : "",
            autocomplete: "",
            name: radios[0].name ?? "",
            options,
        });
        controlsOf.set(fields.at(-1).id, radios);
        radios.forEach((r) => handledNodes.add(r));
    };
    const pushCheckboxGroup = (el, boxes, label, hasStar) => {
        const options = boxes.map((b) => ({
            label: stripRequiredMark(labelOf(b)).text || clean(b.value),
            value: b.value ?? "",
            id: regOpt(b),
        }));
        const checked = boxes.filter((b) => b.checked);
        fields.push({
            id: regField(el),
            widget: "checkbox_group",
            label,
            section: sectionOf(el),
            required: hasStar || el.getAttribute("aria-required") === "true" || !!isMarked(headingOf(boxes[0])),
            held: checked.length > 0,
            value: checked.map((b) => labelOf(b)).join(", "),
            autocomplete: "",
            name: boxes.every((b) => b.name === boxes[0].name) ? boxes[0].name : "",
            options,
        });
        controlsOf.set(fields.at(-1).id, boxes);
        boxes.forEach((b) => handledNodes.add(b));
    };

    for (const el of allElements) {
        if (handledNodes.has(el)) continue;
        const tag = el.tagName;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();

        // ARIA radio group
        if (role === "radiogroup" && isVisible(el)) {
            const radios = [...el.querySelectorAll('[role="radio"], input[type="radio"]')].filter((r) => !r.disabled);
            if (radios.length > 0) {
                pushRadioGroup(el, radios);
                continue;
            }
        }

        // Native radio group (emitted at the first radio's position)
        if (tag === "INPUT" && el.type === "radio" && !el.disabled && el.name) {
            if (seenRadioKeys.has(el.name)) continue;
            seenRadioKeys.add(el.name);
            const radios = radioGroups.get(el.name) ?? [];
            if (radios.length > 0) {
                const container = el.closest("fieldset, [role='radiogroup']");
                pushRadioGroup(container, radios);
            }
            continue;
        }

        // Oracle draws a question that takes several answers as a list of toggles.
        if (tag === "UL" && el.classList.contains("cx-select-pills-container") && isVisible(el)) {
            const toggles = [...el.querySelectorAll("button:not([role=radio])")];
            if (toggles.length) {
                const { text: label, hasStar } = stripRequiredMark(labelOf(el));
                const pressed = toggles.filter((toggle) => toggle.getAttribute("aria-pressed") === "true");
                const words = (toggle) => clean(toggle.textContent);
                fields.push({
                    id: regField(el),
                    widget: "checkbox_group",
                    label,
                    section: sectionOf(el),
                    required: hasStar,
                    held: pressed.length > 0,
                    value: pressed.map(words).join(", "),
                    autocomplete: "",
                    name: "",
                    options: toggles.map((toggle) => ({ label: words(toggle), value: words(toggle), id: regOpt(toggle) })),
                });
                toggles.forEach((toggle) => handledNodes.add(toggle));
                continue;
            }
        }

        // Native checkbox groups inside a labeled fieldset or [role=group] with 2+ checkboxes
        if ((tag === "FIELDSET" || role === "group") && isVisible(el) && !seenCheckboxGroups.has(el)) {
            const boxes = [...el.querySelectorAll('input[type="checkbox"]')].filter((b) => !b.disabled && isChoiceUsable(b));
            const hasOtherInputs = el.querySelector('input:not([type="checkbox"]):not([type="hidden"]), select, textarea');
            const { text: label, hasStar } = stripRequiredMark(boxes.length >= 2 ? questionOver(el, boxes) : "");
            if (boxes.length >= 2 && !hasOtherInputs && label) {
                seenCheckboxGroups.add(el);
                pushCheckboxGroup(el, boxes, label, hasStar);
                continue;
            }
        }

        // Boxes that share a name are the choices of one question, and so is a box without a name
        // among them, such as "Custom".
        if (tag === "INPUT" && el.type === "checkbox" && el.name && !el.disabled && isChoiceUsable(el)) {
            const named = allElements.filter((b) => b.tagName === "INPUT" && b.type === "checkbox" && b.name === el.name
                && b.form === el.form && !b.disabled && isChoiceUsable(b));
            if (named.length >= 2) {
                const { text: label, hasStar } = stripRequiredMark(questionOver(null, named));
                const parent = commonParent(named);
                const loose = [...parent.querySelectorAll('input[type="checkbox"]')]
                    .filter((b) => !b.name && !b.disabled && isChoiceUsable(b));
                pushCheckboxGroup(parent, [...named, ...loose], label, hasStar);
                continue;
            }
        }

        // A choice drawn as a row of buttons that stay pressed, such as Yes and No.
        if (tag === "BUTTON" && el.hasAttribute("aria-pressed") && isVisible(el)) {
            const buttons = [...el.parentElement.children].filter((b) => b.tagName === "BUTTON" && b.hasAttribute("aria-pressed") && isVisible(b));
            if (buttons.length >= 2) {
                pushRadioGroup(el.parentElement, buttons);
                continue;
            }
        }

        // File inputs (may be visually hidden behind a dropzone)
        if (tag === "INPUT" && el.type === "file") {
            // Oracle's import replaces what the form already holds. The resume has a box of its own.
            if (!isFileUsable(el) || el.closest('[class*="apply-flow-profile-import"], [class*="autofill"]')) continue;
            const { text: label, hasStar } = stripRequiredMark(fileLabelOf(el) || "Resume");
            fields.push({
                id: regField(el),
                widget: "file",
                label,
                section: sectionOf(el),
                required: el.required || el.getAttribute("aria-required") === "true" || hasStar || !!isMarked(headingOf(el))
                    || el.closest('[role="group"]')?.getAttribute("aria-required") === "true",
                held: (el.files?.length ?? 0) > 0,
                value: el.files?.[0]?.name ?? "",
                autocomplete: "",
                name: el.name || el.id || "",
                options: [],
            });
            continue;
        }

        // Native inputs, textareas, selects
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
            if (el.disabled || el.readOnly) continue;
            const type = tag === "INPUT" ? (el.type || "text").toLowerCase() : tag.toLowerCase();
            if (["hidden", "submit", "button", "reset", "image", "password", "radio", "file", "range", "color"].includes(type)) continue;
            if (!(type === "checkbox" ? isChoiceUsable(el) : isVisible(el) || isVisible(listBox(el)))) continue;
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const required = el.required || el.getAttribute("aria-required") === "true" || hasStar
                || (type !== "checkbox" || el.closest("[data-field-path]")) && isMarked(headingOf(el));
            if (tag === "SELECT") {
                const opts = [...el.options]
                    .filter((o) => !o.disabled && !isPlaceholderOption(o.textContent, o.value))
                    .map((o) => ({ label: clean(o.textContent), value: o.value, id: null }));
                const sel = el.options[el.selectedIndex];
                const held = !!sel && !isPlaceholderOption(sel.textContent, sel.value);
                fields.push({
                    id: regField(el),
                    widget: "select",
                    label,
                    section: sectionOf(el),
                    required,
                    held,
                    value: held ? clean(sel.textContent) : "",
                    autocomplete: el.getAttribute("autocomplete") ?? "",
                    name: el.name || el.id || "",
                    options: opts,
                });
                continue;
            }
            if (type === "checkbox") {
                fields.push({
                    id: regField(el),
                    widget: "checkbox",
                    label,
                    section: sectionOf(el),
                    required,
                    held: el.checked,
                    value: el.checked ? "Yes" : "",
                    autocomplete: "",
                    name: el.name || el.id || "",
                    options: [],
                });
                continue;
            }
            const isCombo = role === "combobox" || el.getAttribute("aria-haspopup") === "listbox" || !!el.getAttribute("list");
            const widget = isCombo ? "combobox" : (["email", "tel", "number", "url", "date", "month", "textarea"].includes(type) ? type : "text");
            let options = [];
            if (el.list) {
                options = [...el.list.options].map((o) => ({ label: clean(o.value || o.textContent), value: o.value, id: null })).filter((o) => o.label);
            }
            const picked = [...(listBox(el)?.querySelectorAll('[class*="single-value"], [class*="singleValue"], [class*="multi-value__label"], [class*="multiValueLabel"]') ?? [])];
            const val = clean(el.value) || picked.map((one) => clean(one.textContent)).join(", ");
            fields.push({
                id: regField(el),
                widget,
                label,
                section: sectionOf(el),
                required,
                held: val.length > 0,
                value: val,
                autocomplete: el.getAttribute("autocomplete") ?? "",
                name: el.name || el.id || "",
                options,
            });
            continue;
        }

        // Custom ARIA combobox / non-ARIA dropdown trigger / checkbox / contenteditable
        if (!isVisible(el)) continue;
        const cls = typeof el.className === "string" ? el.className.toLowerCase() : "";
        const hasExpanded = el.hasAttribute?.("aria-expanded");
        const looksLikeCustomSelect =
            role === "combobox"
            || (tag === "BUTTON" && el.getAttribute("aria-haspopup") === "listbox")
            || ((tag === "BUTTON" || (tag === "DIV" && el.tabIndex >= 0))
                && (hasExpanded || cls.includes("select") || cls.includes("dropdown"))
                && !el.closest("header, nav, footer")
                && (el.getAttribute("aria-haspopup") === "menu"
                    || el.hasAttribute?.("aria-controls")
                    || isPlaceholderOption(el.textContent, "")));
        if (looksLikeCustomSelect) {
            // Select2 draws its list beside the real one, which was read already.
            if (el.querySelector("input, select") || el.closest(".select2-container")) continue;
            // A date picker's button opens a dialog, and a clear button empties a list: neither is a question.
            if (["dialog", "grid"].includes(el.getAttribute("aria-haspopup"))) continue;
            const shown = clean(el.textContent);
            let named = labelOf(el);
            if (/^(clear|remove|reset|open the drop-?down list)\b/i.test(named)) continue;
            // Some lists put the question and the value shown into one name, such as "State –Select–".
            if (shown && named.length > shown.length && named.endsWith(shown)) {
                named = clean(named.slice(0, named.length - shown.length));
            }
            const { text: label, hasStar } = stripRequiredMark(named);
            if (!label) continue;
            const held = shown.length > 0 && !isPlaceholderOption(shown, "") && shown.toLowerCase() !== label.toLowerCase();
            let options = [];
            const listId = el.getAttribute("aria-controls") || el.getAttribute("aria-owns");
            if (listId) {
                const list = el.getRootNode().getElementById?.(listId) ?? document.getElementById(listId);
                if (list) {
                    options = [...list.querySelectorAll('[role="option"], li')]
                        .map((o) => ({ label: clean(o.textContent), value: clean(o.textContent), id: null }))
                        .filter((o) => o.label);
                }
            }
            fields.push({
                id: regField(el),
                widget: "combobox",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held,
                value: held ? shown : "",
                autocomplete: "",
                name: el.id || "",
                options,
            });
            handledNodes.add(el);
            continue;
        }
        if (role === "checkbox") {
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const checked = el.getAttribute("aria-checked") === "true";
            fields.push({
                id: regField(el),
                widget: "checkbox",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held: checked,
                value: checked ? "Yes" : "",
                autocomplete: "",
                name: el.id || "",
                options: [],
            });
            continue;
        }
        if (el.isContentEditable && !el.parentElement?.isContentEditable) {
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const val = clean(el.textContent);
            fields.push({
                id: regField(el),
                widget: "contenteditable",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held: val.length > 0,
                value: val,
                autocomplete: "",
                name: el.id || "",
                options: [],
            });
        }
    }

    // Collect clickable action buttons and Apply/Next links.
    const buttons = [];
    const seenBtnText = new Set();
    const ACTION_LINK = /\b(apply|next|continue|save|submit|add|upload|autofill|start|proceed|review)\b/i;
    for (const el of allElements) {
        if (handledNodes.has(el) || !isVisible(el)) continue;
        const tag = el.tagName;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();
        const isBtn = tag === "BUTTON"
            || (tag === "INPUT" && ["submit", "button"].includes((el.type || "").toLowerCase()))
            || role === "button";
        const isActionLink = tag === "A" && el.getAttribute("href");
        if (!isBtn && !isActionLink) continue;
        if (el.getAttribute("aria-haspopup") === "listbox") continue;
        const text = clean(el.value || el.textContent || el.getAttribute("aria-label"));
        if (!text || text.length > 80) continue;
        // Oracle's history forms are optional, and the resume already tells what they ask.
        if (/^add\b/i.test(text) && el.closest(".apply-flow-block")) continue;
        if (isActionLink && !ACTION_LINK.test(text)) continue;
        // Some forms keep the buttons that move between their steps in the page's footer.
        // A whole form inside the footer is the site's own, such as a newsletter's.
        const edge = el.closest("header, nav, footer");
        const moves = isBtn && !(edge && el.form && edge.contains(el.form))
            && /^(next|continue|save (and|&) (next|continue)|review|submit)\b/i.test(text);
        if (edge && !moves && !/\bapply\b/i.test(text)) continue;
        const disabled = !!el.disabled || el.getAttribute("aria-disabled") === "true";
        const dedupe = `${text.toLowerCase()}|${disabled}`;
        if (seenBtnText.has(dedupe)) continue;
        seenBtnText.add(dedupe);
        let href = null;
        if (tag === "A") {
            const rawHref = el.getAttribute("href");
            if (rawHref && !rawHref.startsWith("#") && !rawHref.toLowerCase().startsWith("javascript:")) {
                try {
                    const resolved = new URL(rawHref, el.ownerDocument.baseURI).href;
                    if (/^https?:\/\//i.test(resolved)) href = resolved;
                } catch {}
            }
        }
        const opensNewTab = tag === "A" && (el.getAttribute("target") || "").toLowerCase() === "_blank";
        buttons.push({ id: regButton(el), text, disabled, href, opensNewTab });
    }

    // Lists of steps with exactly one step marked as the current one. Only a mark the site sets
    // for the purpose counts: aria-current, a selected tab, or an active item in a list named for steps.
    const stepLists = [];
    const stepParents = new Set();
    const STEP_NAMED = /step|wizard|progress|breadcrumb/i;
    const ACTIVE = /(^|[\s_-])(active|current|selected)([\s_-]|$)/i;
    const namedForSteps = (el) => {
        for (let at = el, depth = 0; at && depth < 3; at = at.parentElement, depth++) {
            const cls = typeof at.className === "string" ? at.className : "";
            if (STEP_NAMED.test(`${cls} ${at.id ?? ""} ${at.getAttribute?.("aria-label") ?? ""}`)) return true;
        }
        return false;
    };
    const isCurrentStep = (el) => {
        if (el.getAttribute("aria-current") === "step") return true;
        if (el.getAttribute("role") === "tab") {
            return el.getAttribute("aria-selected") === "true" && !!el.closest('[role="tablist"]');
        }
        const cls = typeof el.className === "string" ? el.className : "";
        return el.tagName === "LI" && ACTIVE.test(cls) && !!el.parentElement && namedForSteps(el.parentElement);
    };
    for (const marked of allElements) {
        if (!marked.getAttribute || !isVisible(marked) || !isCurrentStep(marked)) continue;
        let item = marked.closest('li, [role="tab"], [role="listitem"]') ?? marked;
        while (item.parentElement && item.parentElement.children.length < 2) item = item.parentElement;
        const parent = item.parentElement;
        if (!parent || stepParents.has(parent)) continue;
        stepParents.add(parent);
        const items = [...parent.children].filter((child) =>
            child.tagName === item.tagName && isVisible(child) && clean(child.textContent));
        const current = items.filter((child) =>
            isCurrentStep(child) || [...child.querySelectorAll("*")].some((inner) => isCurrentStep(inner)));
        if (items.length < 2 || items.length > 12 || current.length !== 1) continue;
        stepLists.push({
            labels: items.map((child) => clean(child.textContent).slice(0, 80)),
            current: items.indexOf(current[0]),
        });
    }

    // Only field-local diagnostics go to the answer model. Do not include raw HTML or
    // unrelated values, hidden inputs, credentials or page scripts.
    for (const field of fields) {
        const el = registry[field.id];
        field.required = !!field.required;
        // Lever's cards can ask in their heading and leave "Choose Yes/No" to the row.
        const card = clean(el.closest('[data-qa="additional-cards"]')?.querySelector("h4")?.textContent ?? "");
        if (/\?\W*$/.test(card) && !field.label.includes("?") && !card.includes(field.label)) field.label = `${card} ${field.label}`;
        const controls = controlsOf.get(field.id) ?? [el];
        field.htmlId = el.id || "";
        // Every name the page itself has for this question.
        const row = controls[0].closest("[data-field-path]");
        const names = [el, ...controls, ...(field.widget === "checkbox" ? [controls[0].parentElement?.parentElement?.parentElement] : [])]
            .flatMap((node) => [node?.id, node?.getAttribute?.("name")]);
        field.keys = [...new Set([row?.dataset.fieldPath, ...names].filter(Boolean))];
        // "I agree" says nothing without the words above it.
        if (field.widget === "checkbox" && field.label.length < 25) {
            const above = stripRequiredMark(wordsBefore(controls));
            if (above.text && !above.text.toLowerCase().includes(field.label.toLowerCase())) {
                field.label = field.label ? `${above.text}: ${field.label}` : above.text;
                field.required ||= above.hasStar;
            }
        }
        // Oracle marks a required question on its label alone, and signs with a plain name field.
        if (el.closest(".input-row")?.querySelector(".input-row__label--required")) field.required = true;
        if (/^please provide a response$/i.test(field.label)) {
            const above = (el.closest(".apply-flow-block")?.innerText ?? "").split(/please provide a response/i)[0];
            field.label = clean(above).slice(0, 600) || field.label;
        }
        if (el.closest(".apply-flow-esign")) {
            field.oracleSignature = /^full name\W*$/i.test(field.label)
                && location.pathname.includes("/hcmUI/CandidateExperience/");
            field.label = "Electronic signature: " + field.label;
        }
        const form = controls[0].form ?? el.form;
        field.formId = form ? register("form", form) : "";
        field.constraints = ["placeholder", "pattern", "min", "max", "maxlength", "step"]
            .filter(key => el.hasAttribute(key))
            .map(key => key + "=" + clean(el.getAttribute(key)).slice(0, 100)).join(", ");
        const invalid = el.getAttribute("aria-invalid") === "true";
        const ref = invalid && (el.getAttribute("aria-errormessage") || el.getAttribute("aria-describedby"));
        const message = ref && ref.split(/\s+/).map(id => el.getRootNode().getElementById?.(id))
            .filter(isVisible).map(node => clean(node.textContent)).join(" ");
        const root = el.getRootNode();
        const linked = el.id && ["_error", "-error", "_err"].map(suffix => root.getElementById?.(el.id + suffix))
            .find(node => node && isVisible(node) && clean(node.textContent));
        const group = el.closest('.form-group, .iCIMS_FieldRow, [data-automation-id^="formField-"]');
        const local = group && group.querySelectorAll("input:not([type=hidden]),textarea,select").length === 1
            && [...group.querySelectorAll('.invalid-feedback,.iCIMS_ErrorMessage,[role=alert],.error-message,[data-automation-id="inputAlert"]')].find(isVisible);
        field.validation = (message || clean((linked || local)?.textContent) || el.validationMessage || (invalid ? "The site marked this field invalid" : "")).slice(0, 240);
    }

    // What the page lets an applicant answer and the passes above did not recognize. Nothing here
    // can be filled. It is named, so that no application goes out as if it were not there.
    const unfamiliar = [];
    const known = fields.flatMap((field) => controlsOf.get(field.id) ?? [registry[field.id]]);
    const isSend = (el) => /^(submit|apply|send)\b/i.test(clean(el.value || el.textContent));
    const send = allElements.filter((el) => (el.tagName === "BUTTON" || el.type === "submit") && isVisible(el) && isSend(el)
        && !el.closest("header, nav, footer")).at(-1);
    const inPage = known.filter((el) => el.getRootNode() === document && !el.closest("header, nav, footer"));
    const area = inPage.length ? commonParent([...inPage, ...(send ? [send] : [])]) : null;
    if (area) {
        const OUTSIDE = 'header, nav, footer, [class*="cookie" i], [id*="cookie" i], [class*="captcha" i], [class*="turnstile" i], [class*="autofill"], '
            + '[class*="apply-flow-profile-import"], .awli-application-row, [role="alert"], [aria-hidden="true"]';
        // What a known control draws around itself: its list, its calendar, its flags, its buttons.
        const PARTS = '.select__container, .select2-container, .iti, .react-datepicker-wrapper, .react-datepicker, .file-upload, [class*="_inputContainer_"], '
            + '[role="listbox"], [role="dialog"], [role="toolbar"], .application-dropdown, .resume-upload-label';
        const ROLES = "slider spinbutton switch radio checkbox textbox searchbox combobox listbox menuitemradio menuitemcheckbox option tree grid".split(" ");
        const ACTION = /^(attach|upload|browse|choose|select) ?(a )?(files?|resume.*|cv.*)?$|^(dropbox|google drive|onedrive|enter manually|paste|remove|delete|clear|reset|cancel|close|edit|replace|undo)\b|^(submit|apply|send|next|continue|back|previous|save|review|sign in|log in)\b|^(add|autofill|import|parse|copy|share|show|hide|view|read|see|learn|expand|collapse|open|toggle|locate me|select country|x|×)\b/i;
        const nameOf = (el) => clean(el.value || el.textContent || el.getAttribute("aria-label") || el.title);
        const familiar = (el) => known.some((node) => node === el || node.contains(el) || el.contains(node))
            || known.some((node) => [...(node.labels ?? [])].some((label) => label === el || label.contains(el)));
        // The open list of a known control, wherever the page draws it.
        const listed = known.flatMap((node) => `${node.getAttribute("aria-controls") ?? ""} ${node.getAttribute("aria-owns") ?? ""}`.split(/\s+/))
            .filter(Boolean).map((id) => document.getElementById(id)).filter(Boolean);
        const asks = (el) => {
            const tag = el.tagName;
            const role = (el.getAttribute("role") ?? "").toLowerCase();
            if (["INPUT", "SELECT", "TEXTAREA"].includes(tag)) return !el.disabled && !["hidden", "submit", "button", "reset", "image"].includes(el.type);
            if (["CANVAS", "IFRAME", "OBJECT", "EMBED", "AUDIO", "VIDEO"].includes(tag)) return true;
            // A paragraph drawn with a text editor that is locked.
            if (role === "textbox" && el.getAttribute("contenteditable") === "false") return false;
            if (ROLES.includes(role) || el.isContentEditable) return true;
            if (tag === "BUTTON" || role === "button") return !el.disabled && !ACTION.test(nameOf(el).replace(/^[^\p{L}\p{N}×]+/u, "")) && (!!nameOf(el) || !el.closest(PARTS));
            if (tag === "A" || el.closest("a[href], button, label, summary")) return false;
            // An element of the site's own making that keeps its inside to itself.
            if (tag.includes("-") && !el.shadowRoot && !el.children.length && !clean(el.textContent)) return true;
            if (el.draggable && tag !== "IMG") return true;
            // The heading of a note that opens and closes asks nothing.
            if (el.hasAttribute("aria-expanded") || el.closest("details, [data-open]")) return false;
            const cursor = (node) => ["pointer", "grab", "crosshair"].includes(getComputedStyle(node).cursor);
            return el.tabIndex >= 0 && el.hasAttribute("tabindex") || !!el.onclick || cursor(el) && !cursor(el.parentElement);
        };
        const found = allElements.filter((el) => area.contains(el) && el !== area && isVisible(el) && !el.closest(OUTSIDE) && !familiar(el)
            && !listed.some((list) => list.contains(el))
            && asks(el) && !known.some((node) => node.closest(PARTS)?.contains(el)
                || node.classList.contains("select2-hidden-accessible") && node.parentElement.contains(el)));
        const groups = [];
        for (const el of found) {
            if (groups.some((group) => group.some((other) => other.contains(el)))) continue;
            // Neighbors with nothing known between them are one question, as five stars are.
            const near = groups.find((group) => {
                const parent = commonParent([...group, el]);
                return parent && parent !== area && !known.some((node) => parent.contains(node))
                    && group.every((other) => other.tagName === el.tagName);
            });
            if (near) near.push(el);
            else groups.push([el]);
        }
        for (const group of groups) {
            const above = stripRequiredMark(wordsBefore(group)).text;
            const own = clean(group[0].getAttribute("aria-label") || (group[0].labels?.[0] ? textWithoutControls(group[0].labels[0]) : ""));
            const label = own && !above.includes(own) && group.length === 1 ? own : above || own || nameOf(group[0]);
            unfamiliar.push({ id: register("u", group[0]), label: label.slice(0, 300), control: (group[0].getAttribute("role") || group[0].type || group[0].tagName).toLowerCase() });
        }
        // A question row in which nothing was recognized at all.
        const ROWS = "[data-field-path], .application-question, .field-wrapper, fieldset, label, legend";
        for (const row of area.querySelectorAll(ROWS)) {
            if (!isVisible(row) || row.closest(OUTSIDE) || row.closest(PARTS)) continue;
            // Greenhouse takes the file input away once it has the file.
            if (row.querySelector(".file-upload__filename")) continue;
            const words = stripRequiredMark(textWithoutControls(row)).text;
            if (!words || unfamiliar.some((one) => one.label === words || registry[one.id] && (row.contains(registry[one.id])))) continue;
            const belongs = known.some((node) => row.contains(node) || [...(node.labels ?? [])].includes(row)
                || headingOf(node) === row || headingOf(node)?.contains(row)
                || (node.closest("[data-field-path], .application-question, .file-upload, fieldset, .select__container, .iti, .input-wrapper, [role=group]")?.contains(row) ?? false)
                || (node.getAttribute("aria-labelledby") ?? "").split(/\s+/).includes(row.id || " "));
            if (belongs || row.control && row.control.type === "hidden") continue;
            if (row.tagName === "LEGEND" && known.some((node) => row.parentElement.contains(node))) continue;
            // A row that only tells the applicant something asks nothing.
            const asked = row.matches("[data-field-path]") || isMarked(row) || /[?:*\u2731]\s*$/.test(clean(row.textContent))
                || [...row.querySelectorAll("*")].some((el) => ["IMG", "SVG", "CANVAS"].includes(el.tagName.toUpperCase()) || el.tagName.includes("-"));
            if (!asked) continue;
            unfamiliar.push({ id: register("u", row), label: words.slice(0, 300), control: "question" });
        }
        // Words that ask something and stand over nothing the scan recognized.
        const plain = (text) => clean(text).toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim();
        // Text spills out of a box without height, which is how Ashby's page lays out bare text.
        const isPainted = (el) => {
            if (isVisible(el)) return true;
            if (!el.getClientRects().length || el.closest('[hidden], [aria-hidden="true"]')) return false;
            const { visibility, opacity, overflow } = getComputedStyle(el);
            const range = document.createRange();
            range.selectNodeContents(el);
            const { width, height } = range.getBoundingClientRect();
            return visibility === "visible" && opacity !== "0" && overflow === "visible" && width > 0 && height > 0;
        };
        const ownWords = (el) => clean([...el.childNodes].filter((node) => node.nodeType === 3).map((node) => node.nodeValue).join(" "));
        const heard = [...fields.flatMap((field) => [field.label, field.section, ...field.options.map((option) => option.label)]), ...unfamiliar.map((one) => one.label)].map(plain);
        for (const el of allElements) {
            if (!area.contains(el) || !isPainted(el) || el.closest(OUTSIDE) || el.closest(PARTS) || el.closest("a, button, h1, h2")) continue;
            const words = ownWords(el);
            if (words.length < 6 || words.length > 200 || !/[?*\u2731]$/.test(words) || heard.some((label) => label.includes(plain(words)))) continue;
            // The help text of a question that is already listed.
            if (el.closest('[id$="-description"], [class*="description" i]')) continue;
            if (known.some((node) => (node.closest("[data-field-path], .application-question, .field-wrapper, fieldset, label")?.contains(el) || headingOf(node)?.contains(el))
                    && !!(el.compareDocumentPosition(node) & Node.DOCUMENT_POSITION_FOLLOWING)
                || (node.getAttribute("aria-describedby") ?? "").split(/\s+/).some((id) => id && document.getElementById(id)?.contains(el)))) continue;
            // A heading inside a longer text: sentences follow it, not something to answer.
            const next = allElements.slice(allElements.indexOf(el) + 1).find((node) => !el.contains(node) && isVisible(node)
                && (/^(img|svg|canvas|input|select|textarea|button)$/i.test(node.tagName) || node.tagName.includes("-") || ownWords(node)));
            if (next && ownWords(next).length > 40 && !/[?*\u2731]$/.test(ownWords(next))) continue;
            unfamiliar.push({ id: register("u", el), label: stripRequiredMark(words).text, control: "question" });
            heard.push(plain(words));
        }
    }

    // Visible errors
    const errors = [];
    const seenErrors = new Set();
    for (const el of allElements) {
        if (!isVisible(el)) continue;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();
        const cls = typeof el.className === "string" ? el.className.toLowerCase() : "";
        if (role === "alert" || cls.includes("error-message") || cls.includes("field-error") || cls.includes("invalid-feedback")) {
            const text = clean(el.textContent);
            // Oracle reads the bare name of a message out when its text is missing.
            if (/^apply-flow\./.test(text)) continue;
            if (text && text.length < 240 && !seenErrors.has(text)) {
                seenErrors.add(text);
                errors.push(text);
            }
        }
    }

    // Sites keep dialogs such as an idle warning in the page while they are hidden, headings included.
    const shownHeading = clean([...document.querySelectorAll("h1, h2")].find(isVisible)?.textContent);

    // Detection flags
    const bodyText = (document.body?.innerText ?? "").slice(0, 12000);
    const hasPassword = allElements.some((el) => el.tagName === "INPUT" && el.type === "password" && isVisible(el));
    const signInHeading = fields.length <= 2 && /\b(sign in|log in|login|create an account|enter verification code)\b/i.test(
        shownHeading
    );
    // Some applications ask for a new password beside the resume. A sign-in page takes no resume.
    const signIn = (hasPassword && !fields.some((field) => field.widget === "file")) || signInHeading;
    const closed = fields.length === 0 && /\b(job (is )?(no longer|closed|filled|expired)|position has been filled|no longer accepting applications|posting (is )?(closed|expired|unavailable)|this job has expired)\b/i.test(bodyText);
    const solvedCaptcha = [...document.querySelectorAll('textarea[name="g-recaptcha-response"], textarea[name="h-captcha-response"], input[name="cf-turnstile-response"]')]
        .some((el) => (el.value ?? "").trim().length > 0);
    const challenges = 'iframe[src*="/recaptcha/"][src*="bframe"], iframe[src*="/recaptcha/"][src*="anchor"], iframe[src*="hcaptcha.com"], iframe[src*="challenges.cloudflare.com"]';
    const captcha = !solvedCaptcha && [...document.querySelectorAll(challenges)].some((frame) => {
        const src = frame.getAttribute("src") ?? "";
        // An invisible hCaptcha keeps that word when it opens a puzzle for the user, in a frame of its own.
        const puzzle = src.includes("frame=challenge");
        if ((src.includes("size=invisible") && !puzzle) || frame.closest(".grecaptcha-badge")) return false;
        const box = frame.getBoundingClientRect();
        if (puzzle && (box.right <= 0 || box.bottom <= 0)) return false;
        return box.width > 80 && box.height > 40 && getComputedStyle(frame).visibility !== "hidden";
    });

    const heading = shownHeading.slice(0, 160);
    const main = document.querySelector("main, [role='main'], article") ?? document.body;
    const description = (main?.innerText ?? "").replace(/\n{3,}/g, "\n\n").trim().slice(0, 6000);

    return {
        documentId: String(performance.timeOrigin),
        url: location.href,
        title: document.title.replace(/^[\u2800-\u28ff] /, "").trim(),
        heading,
        description,
        iframeUrls,
        formIframes,
        closed,
        captcha,
        signIn,
        errors,
        buttons,
        fields,
        unfamiliar,
        stepLists,
    };
})()
