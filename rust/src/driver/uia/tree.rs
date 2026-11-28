use std::collections::HashSet;
use std::mem::ManuallyDrop;
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;

use regex::Regex;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR, VT_I4, VariantClear};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationCondition, IUIAutomationElement, IUIAutomationTreeWalker,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, ToggleState_On,
    TreeScope_Children, TreeScope_Descendants, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
    UIA_ControlTypePropertyId, UIA_DataItemControlTypeId, UIA_EditControlTypeId,
    UIA_GroupControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
    UIA_ListControlTypeId, UIA_ListItemControlTypeId, UIA_TableControlTypeId,
    UIA_TextControlTypeId, UIA_TogglePatternId, UIA_ValuePatternId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_SHOWNOACTIVATE, ShowWindow};
use windows::core::BSTR;

use crate::driver::{ChatMessage, ImageDetail, MessageRole};
use crate::error::{DriverError, Result};
use crate::process::find_gemini_pids;

static RE_STOP_BTN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)stop (response|generating)").expect("valid stop regex"));
static RE_CITATIONS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)citations?\s+from\s+(.+?)\.\s*Press Enter").expect("valid citation regex"));
static RE_CITATION_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*,\s*|\s+and\s+").expect("valid citation split regex"));
static RE_TRAILING_WS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+\n").expect("valid ws regex"));
static RE_MULTI_NL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid nl regex"));

pub struct VariantGuard(pub VARIANT);

impl Drop for VariantGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

pub fn variant_i32(val: i32) -> VariantGuard {
    VariantGuard(VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { lVal: val },
            }),
        },
    })
}

pub fn variant_bstr(val: &str) -> VariantGuard {
    VariantGuard(VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    bstrVal: ManuallyDrop::new(BSTR::from(val)),
                },
            }),
        },
    })
}

pub struct UiaCtx {
    pub automation: IUIAutomation,
    pub walker: IUIAutomationTreeWalker,
}

impl UiaCtx {
    pub fn prop_i32(&self, prop_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID, val: i32) -> Result<IUIAutomationCondition> {
        let v = variant_i32(val);
        unsafe { Ok(self.automation.CreatePropertyCondition(prop_id, &v.0)?) }
    }

    pub fn prop_bstr(&self, prop_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID, val: &str) -> Result<IUIAutomationCondition> {
        let v = variant_bstr(val);
        unsafe { Ok(self.automation.CreatePropertyCondition(prop_id, &v.0)?) }
    }

    pub fn true_condition(&self) -> Result<IUIAutomationCondition> {
        unsafe { Ok(self.automation.CreateTrueCondition()?) }
    }

    pub fn and_condition(&self, a: &IUIAutomationCondition, b: &IUIAutomationCondition) -> Result<IUIAutomationCondition> {
        unsafe { Ok(self.automation.CreateAndCondition(a, b)?) }
    }
}

pub fn safe_name(el: &IUIAutomationElement) -> String {
    unsafe { el.CurrentName().map(|b| b.to_string()).unwrap_or_default() }
}

pub fn safe_class(el: &IUIAutomationElement) -> String {
    unsafe { el.CurrentClassName().map(|b| b.to_string()).unwrap_or_default() }
}

pub fn safe_control_type(el: &IUIAutomationElement) -> Option<UIA_CONTROLTYPE_ID> {
    unsafe { el.CurrentControlType().ok() }
}

pub fn safe_pid(el: &IUIAutomationElement) -> Option<u32> {
    unsafe { el.CurrentProcessId().ok().map(|id| id as u32) }
}

pub fn safe_hwnd(el: &IUIAutomationElement) -> Option<HWND> {
    unsafe {
        let h = el.CurrentNativeWindowHandle().ok()?;
        if h.0.is_null() { None } else { Some(h) }
    }
}

pub fn safe_rect(el: &IUIAutomationElement) -> Option<RECT> {
    unsafe {
        let r = el.CurrentBoundingRectangle().ok()?;
        if r.right <= r.left || r.bottom <= r.top {
            None
        } else {
            Some(r)
        }
    }
}

pub fn safe_is_enabled(el: &IUIAutomationElement) -> bool {
    unsafe { el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true) }
}

pub fn get_value(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let pat: IUIAutomationValuePattern = el.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
        pat.CurrentValue().ok().map(|b| b.to_string())
    }
}

pub fn set_value(el: &IUIAutomationElement, value: &str) -> Result<()> {
    unsafe {
        let pat: IUIAutomationValuePattern = el
            .GetCurrentPatternAs(UIA_ValuePatternId)
            .map_err(|_| DriverError::Other("Element does not support ValuePattern.".to_string()))?;
        let bstr = BSTR::from(value);
        pat.SetValue(&bstr)?;
        Ok(())
    }
}

pub fn first_child(ctx: &UiaCtx, el: &IUIAutomationElement) -> Option<IUIAutomationElement> {
    unsafe { ctx.walker.GetFirstChildElement(el).ok() }
}

pub fn next_sibling(ctx: &UiaCtx, el: &IUIAutomationElement) -> Option<IUIAutomationElement> {
    unsafe { ctx.walker.GetNextSiblingElement(el).ok() }
}

pub fn find_first_by_control_type(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    ct: UIA_CONTROLTYPE_ID,
) -> Option<IUIAutomationElement> {
    let cond = ctx.prop_i32(UIA_ControlTypePropertyId, ct.0).ok()?;
    unsafe { root.FindFirst(TreeScope_Descendants, &cond).ok() }
}

pub fn find_all_by_control_type(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    ct: UIA_CONTROLTYPE_ID,
) -> Vec<IUIAutomationElement> {
    let Ok(cond) = ctx.prop_i32(UIA_ControlTypePropertyId, ct.0) else {
        return Vec::new();
    };
    element_array_to_vec(unsafe { root.FindAll(TreeScope_Descendants, &cond).ok() })
}

pub fn find_first_by_automation_id(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    automation_id: &str,
) -> Option<IUIAutomationElement> {
    let cond = ctx.prop_bstr(UIA_AutomationIdPropertyId, automation_id).ok()?;
    unsafe { root.FindFirst(TreeScope_Descendants, &cond).ok() }
}

pub fn find_all_by_automation_id(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    automation_id: &str,
) -> Vec<IUIAutomationElement> {
    let Ok(cond) = ctx.prop_bstr(UIA_AutomationIdPropertyId, automation_id) else {
        return Vec::new();
    };
    element_array_to_vec(unsafe { root.FindAll(TreeScope_Descendants, &cond).ok() })
}

pub fn element_array_to_vec(
    arr: Option<windows::Win32::UI::Accessibility::IUIAutomationElementArray>,
) -> Vec<IUIAutomationElement> {
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    unsafe {
        let len = arr.Length().unwrap_or(0);
        for i in 0..len {
            if let Ok(el) = arr.GetElement(i) {
                out.push(el);
            }
        }
    }
    out
}

fn child_elements(ctx: &UiaCtx, el: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
    let mut out = Vec::new();
    let mut child = first_child(ctx, el);
    while let Some(c) = child {
        child = next_sibling(ctx, &c);
        out.push(c);
    }
    out
}

pub fn find_descendant_by_class(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    class_part: &str,
) -> Option<IUIAutomationElement> {
    let mut stack = child_elements(ctx, root);
    stack.reverse();
    while let Some(c) = stack.pop() {
        if safe_class(&c).contains(class_part) {
            return Some(c);
        }
        let mut children = child_elements(ctx, &c);
        children.reverse();
        stack.extend(children);
    }
    None
}

pub fn find_edit(ctx: &UiaCtx, doc: &IUIAutomationElement) -> Option<IUIAutomationElement> {
    let mut fallback = None;
    for ed in find_all_by_control_type(ctx, doc, UIA_EditControlTypeId) {
        if safe_class(&ed).contains("ql-editor") {
            return Some(ed);
        }
        if fallback.is_none() {
            fallback = Some(ed);
        }
    }
    fallback
}

pub fn find_button_by_name(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    name: &str,
) -> Option<IUIAutomationElement> {
    find_all_by_control_type(ctx, root, UIA_ButtonControlTypeId)
        .into_iter()
        .find(|b| safe_name(b).eq_ignore_ascii_case(name))
}

pub fn find_button_by_prefix(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    prefix: &str,
) -> Option<IUIAutomationElement> {
    let p_low = prefix.to_ascii_lowercase();
    find_all_by_control_type(ctx, root, UIA_ButtonControlTypeId)
        .into_iter()
        .find(|b| safe_name(b).to_ascii_lowercase().starts_with(&p_low))
}

pub fn find_button_by_regex(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    re: &Regex,
) -> Option<IUIAutomationElement> {
    find_all_by_control_type(ctx, root, UIA_ButtonControlTypeId)
        .into_iter()
        .find(|b| re.is_match(&safe_name(b)))
}

pub fn find_hyperlink_by_name(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    name: &str,
) -> Option<IUIAutomationElement> {
    find_all_by_control_type(ctx, root, UIA_HyperlinkControlTypeId)
        .into_iter()
        .find(|l| safe_name(l).trim().eq_ignore_ascii_case(name))
}

pub fn find_hyperlink_by_url_regex(
    ctx: &UiaCtx,
    root: &IUIAutomationElement,
    re: &Regex,
) -> Option<IUIAutomationElement> {
    find_all_by_control_type(ctx, root, UIA_HyperlinkControlTypeId)
        .into_iter()
        .find(|l| {
            let val = get_value(l).unwrap_or_default();
            re.is_match(&val)
        })
}

pub fn find_gemini_window(ctx: &UiaCtx, ensure_visible: bool) -> Option<IUIAutomationElement> {
    let pids: HashSet<u32> = find_gemini_pids().into_iter().collect();
    if pids.is_empty() {
        return None;
    }

    let root = unsafe { ctx.automation.GetRootElement().ok()? };
    let cond = ctx.prop_i32(UIA_ControlTypePropertyId, UIA_WindowControlTypeId.0).ok()?;
    let wins = element_array_to_vec(unsafe { root.FindAll(TreeScope_Children, &cond).ok() });

    let mut best: Option<IUIAutomationElement> = None;
    for w in wins {
        let Some(pid) = safe_pid(&w) else {
            continue;
        };
        if !pids.contains(&pid) {
            continue;
        }
        let cls = safe_class(&w);
        let name = safe_name(&w);
        if cls == "Chrome_WidgetWin_1" && name == "Gemini" {
            best = Some(w);
            break;
        }
        if best.is_none() && cls == "Chrome_WidgetWin_1" && !name.is_empty() {
            best = Some(w);
        }
    }

    if let Some(ref w) = best
        && ensure_visible
        && let Some(hwnd) = safe_hwnd(w)
        && unsafe { IsIconic(hwnd).as_bool() }
    {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        thread::sleep(Duration::from_millis(350));
    }

    best
}

pub fn require_gemini_window(ctx: &UiaCtx, ensure_visible: bool) -> Result<IUIAutomationElement> {
    find_gemini_window(ctx, ensure_visible)
        .ok_or_else(|| DriverError::Other("Gemini desktop window was not found.".to_string()))
}

pub fn find_root_docs(ctx: &UiaCtx, win: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
    let mut docs = find_all_by_automation_id(ctx, win, "RootWebArea");
    if docs.is_empty() {
        // First UIA probe wakes Chromium's lazy accessibility tree.
        if let Ok(true_cond) = ctx.true_condition() {
            let _ = unsafe { win.FindFirst(TreeScope_Subtree, &true_cond) };
        }
        thread::sleep(Duration::from_millis(450));
        docs = find_all_by_automation_id(ctx, win, "RootWebArea");
    }
    docs
}

pub struct DiscoveredDocs {
    pub gemini_doc: Option<IUIAutomationElement>,
    pub auth_doc: Option<IUIAutomationElement>,
    pub target_urls: Vec<String>,
}

pub fn find_docs(ctx: &UiaCtx, win: &IUIAutomationElement) -> DiscoveredDocs {
    let mut gemini_doc = None;
    let mut auth_doc = None;
    let mut target_urls = Vec::new();

    for d in find_root_docs(ctx, win) {
        let url = get_value(&d).unwrap_or_default();
        let name = safe_name(&d);
        if !url.is_empty() {
            target_urls.push(url.clone());
        }
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("https://gemini.google.com") {
            gemini_doc = Some(d);
        } else if lower.starts_with("https://accounts.google.com") || lower.contains("/sign_in/") {
            auth_doc = Some(d);
        } else if gemini_doc.is_none() && name == "Google Gemini" {
            gemini_doc = Some(d);
        }
    }

    DiscoveredDocs {
        gemini_doc,
        auth_doc,
        target_urls,
    }
}

pub fn require_gemini_doc(ctx: &UiaCtx) -> Result<IUIAutomationElement> {
    let win = require_gemini_window(ctx, true)?;
    let docs = find_docs(ctx, &win);
    if let Some(doc) = docs.gemini_doc {
        return Ok(doc);
    }
    if let Some(auth_doc) = docs.auth_doc {
        let url = get_value(&auth_doc).filter(|s| !s.is_empty());
        return Err(DriverError::sign_in_required(
            format!(
                "Gemini is not signed in ({}). {}",
                url.as_deref().unwrap_or("sign-in screen"),
                crate::error::SIGN_IN_HINT
            ),
            url,
        ));
    }
    Err(DriverError::Other(
        "No Gemini web document found in Gemini window.".to_string(),
    ))
}

#[derive(Default)]
pub struct SnapshotScan {
    pub account: Option<String>,
    pub editor_text: Option<String>,
    pub editor_empty: Option<bool>,
    pub editor_placeholder: Option<String>,
    pub streaming: bool,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub mode_options: Vec<String>,
    pub messages: Vec<ChatMessage>,
}

pub fn scan_document(ctx: &UiaCtx, doc: &IUIAutomationElement) -> SnapshotScan {
    let mut scan = SnapshotScan::default();
    walk_snapshot(ctx, doc, &mut scan);
    scan
}

fn walk_snapshot(ctx: &UiaCtx, doc: &IUIAutomationElement, scan: &mut SnapshotScan) {
    let mut stack = vec![doc.clone()];
    while let Some(el) = stack.pop() {
        let Some(ct) = safe_control_type(&el) else {
            continue;
        };
        let cls = safe_class(&el);
        let name = safe_name(&el);

        if ct == UIA_HyperlinkControlTypeId && name.starts_with("Google Account:") {
            if let Some(s) = name.find('(')
                && let Some(rel_e) = name[s + 1..].find(')')
            {
                scan.account = Some(name[s + 1..s + 1 + rel_e].to_string());
            }
        } else if ct == UIA_EditControlTypeId && (cls.contains("ql-editor") || scan.editor_text.is_none()) {
            let is_blank = cls.contains("ql-blank");
            let val = get_value(&el).unwrap_or_default();
            if is_blank {
                scan.editor_text = Some(String::new());
                scan.editor_empty = Some(true);
                scan.editor_placeholder = Some(val.trim().to_string());
            } else {
                let trimmed = val.trim_end_matches(&['\r', '\n'][..]).to_string();
                let empty = trimmed.trim().is_empty();
                scan.editor_text = Some(trimmed);
                scan.editor_empty = Some(empty);
                scan.editor_placeholder = Some(name);
            }
        } else if ct == UIA_ButtonControlTypeId {
            if RE_STOP_BTN.is_match(&name) {
                scan.streaming = true;
            } else if name.to_ascii_lowercase().starts_with("open mode picker") {
                let lower = name.to_ascii_lowercase();
                if let Some(idx) = lower.find("currently ") {
                    scan.model = Some(name[idx + "currently ".len()..].trim().to_string());
                }
            } else if cls.contains("gem-segmented-button-action") {
                let lower = name.trim().to_ascii_lowercase();
                if lower == "chat" || lower == "task" {
                    if !scan.mode_options.contains(&lower) {
                        scan.mode_options.push(lower.clone());
                    }
                    if let Ok(tp) = unsafe { el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
                        && let Ok(state) = unsafe { tp.CurrentToggleState() }
                        && state == ToggleState_On
                    {
                        scan.mode = Some(lower);
                    }
                }
            }
        } else if ct == UIA_GroupControlTypeId && cls.contains("user-query-bubble-with-background") {
            let text = extract_text(ctx, &el, false);
            scan.messages.push(ChatMessage {
                role: MessageRole::User,
                text,
                images: None,
                image_details: None,
                citations: None,
            });
            continue;
        } else if ct == UIA_GroupControlTypeId && cls.contains("presented-response-container") {
            let md = find_descendant_by_class(ctx, &el, "markdown-main-panel");
            let content_root = md.as_ref().unwrap_or(&el);
            let text = extract_text(ctx, content_root, true);
            let details = collect_image_details(ctx, content_root);
            let citations = collect_citations(ctx, content_root);
            scan.messages.push(ChatMessage {
                role: MessageRole::Model,
                text,
                images: Some(details.len()),
                image_details: if details.is_empty() { None } else { Some(details) },
                citations: if citations.is_empty() { None } else { Some(citations) },
            });
            continue;
        }

        let mut children = child_elements(ctx, &el);
        children.reverse();
        stack.extend(children);
    }
}

pub fn collect_images(ctx: &UiaCtx, root: &IUIAutomationElement) -> Vec<IUIAutomationElement> {
    let mut list = Vec::new();
    let mut stack = child_elements(ctx, root);
    stack.reverse();
    while let Some(c) = stack.pop() {
        let cls = safe_class(&c);
        if cls.contains("cdk-visually-hidden") {
            continue;
        }
        if safe_control_type(&c) == Some(UIA_ImageControlTypeId) {
            list.push(c);
        } else {
            let mut children = child_elements(ctx, &c);
            children.reverse();
            stack.extend(children);
        }
    }
    list
}

pub fn collect_image_details(ctx: &UiaCtx, root: &IUIAutomationElement) -> Vec<ImageDetail> {
    collect_images(ctx, root)
        .into_iter()
        .map(|img| {
            let (w, h) = safe_rect(&img)
                .map(|r| (r.right - r.left, r.bottom - r.top))
                .unwrap_or((0, 0));
            ImageDetail {
                alt: safe_name(&img),
                width: w,
                height: h,
                bytes: None,
                path: None,
            }
        })
        .collect()
}

pub fn collect_citations(ctx: &UiaCtx, root: &IUIAutomationElement) -> Vec<String> {
    let mut sources = Vec::new();
    let mut seen = HashSet::new();
    for btn in find_all_by_control_type(ctx, root, UIA_ButtonControlTypeId) {
        let name = safe_name(&btn);
        if let Some(caps) = RE_CITATIONS.captures(&name)
            && let Some(raw) = caps.get(1)
        {
            for part in RE_CITATION_SPLIT.split(raw.as_str()) {
                let s = part.trim();
                let key = s.to_ascii_lowercase();
                if !s.is_empty() && !seen.contains(&key) {
                    seen.insert(key);
                    sources.push(s.to_string());
                }
            }
        }
    }
    sources
}

fn normalize_extracted_text(raw: &str) -> String {
    let raw = raw
        .replace('\u{00a0}', " ")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let raw = RE_TRAILING_WS.replace_all(&raw, "\n");
    let raw = RE_MULTI_NL.replace_all(&raw, "\n\n");
    raw.trim().to_string()
}

pub fn extract_text(ctx: &UiaCtx, el: &IUIAutomationElement, is_markdown: bool) -> String {
    enum TextStep {
        Visit(IUIAutomationElement, bool),
        EndBlockOrRow,
        StartMarkdownChild(IUIAutomationElement, bool),
        EndMarkdownChild {
            before_len: usize,
            add_paragraph_break: bool,
        },
        FinishCell,
    }

    let mut cur_sb = String::new();
    let mut sb_stack: Vec<String> = Vec::new();
    let mut stack = vec![TextStep::Visit(el.clone(), is_markdown)];

    while let Some(step) = stack.pop() {
        match step {
            TextStep::EndBlockOrRow => {
                if !cur_sb.is_empty() && !cur_sb.ends_with('\n') {
                    cur_sb.push('\n');
                }
            }
            TextStep::StartMarkdownChild(child_el, add_paragraph_break) => {
                let before_len = cur_sb.len();
                stack.push(TextStep::EndMarkdownChild {
                    before_len,
                    add_paragraph_break,
                });
                stack.push(TextStep::Visit(child_el, true));
            }
            TextStep::EndMarkdownChild {
                before_len,
                add_paragraph_break,
            } => {
                if cur_sb.len() > before_len && add_paragraph_break {
                    cur_sb.push_str("\n\n");
                }
            }
            TextStep::FinishCell => {
                let cell = normalize_extracted_text(&cur_sb);
                cur_sb = sb_stack.pop().unwrap_or_default();
                if !cell.is_empty() {
                    if !cur_sb.is_empty() && !cur_sb.ends_with('\n') && !cur_sb.ends_with('|') {
                        cur_sb.push_str(" | ");
                    }
                    cur_sb.push_str(&cell);
                }
            }
            TextStep::Visit(node, node_is_markdown) => {
                let Some(ct) = safe_control_type(&node) else {
                    continue;
                };
                let cls = safe_class(&node);
                let name = safe_name(&node);

                if cls.contains("cdk-visually-hidden") || cls.contains("screen-reader") {
                    continue;
                }
                if ct == UIA_ButtonControlTypeId {
                    continue;
                }
                if ct == UIA_TextControlTypeId {
                    if !name.is_empty() {
                        cur_sb.push_str(&name);
                    }
                    continue;
                }

                let is_block = ct == UIA_ListItemControlTypeId
                    || ct == UIA_ListControlTypeId
                    || ct == UIA_TableControlTypeId
                    || (ct == UIA_GroupControlTypeId
                        && (cls.contains("code-block") || cls.contains("table-content")));

                let first = first_child(ctx, &node);
                let is_row = ct == UIA_DataItemControlTypeId
                    && first
                        .as_ref()
                        .and_then(safe_control_type)
                        == Some(UIA_DataItemControlTypeId);

                if ct == UIA_DataItemControlTypeId && !is_row {
                    if !name.is_empty() {
                        if !cur_sb.is_empty() && !cur_sb.ends_with('\n') && !cur_sb.ends_with('|') {
                            cur_sb.push_str(" | ");
                        }
                        cur_sb.push_str(&name);
                    } else if let Some(first_c) = first {
                        sb_stack.push(std::mem::take(&mut cur_sb));
                        stack.push(TextStep::FinishCell);
                        let mut children = Vec::new();
                        let mut cur = Some(first_c);
                        while let Some(c) = cur {
                            cur = next_sibling(ctx, &c);
                            children.push(c);
                        }
                        for c in children.into_iter().rev() {
                            stack.push(TextStep::Visit(c, false));
                        }
                    }
                    continue;
                }

                if (is_block || is_row) && !cur_sb.is_empty() && !cur_sb.ends_with('\n') {
                    cur_sb.push('\n');
                }
                if is_block || is_row {
                    stack.push(TextStep::EndBlockOrRow);
                }

                let mut children = Vec::new();
                let mut cur = first;
                while let Some(c) = cur {
                    cur = next_sibling(ctx, &c);
                    children.push(c);
                }

                let direct_markdown_child = node_is_markdown && cls.contains("markdown-main-panel");
                if direct_markdown_child {
                    for i in (0..children.len()).rev() {
                        let cur_el = &children[i];
                        let cur_ct = safe_control_type(cur_el);
                        if cur_ct == Some(UIA_TextControlTypeId) && safe_name(cur_el).trim().is_empty() {
                            continue;
                        }
                        let mut add_paragraph_break = false;
                        if cur_ct == Some(UIA_TextControlTypeId) {
                            let mut next_el = None;
                            for candidate in &children[i + 1..] {
                                let nct = safe_control_type(candidate);
                                if nct == Some(UIA_TextControlTypeId) && safe_name(candidate).trim().is_empty() {
                                    continue;
                                }
                                next_el = Some(candidate);
                                break;
                            }
                            let mut same_line = false;
                            if let Some(nxt) = next_el
                                && safe_control_type(nxt) == Some(UIA_TextControlTypeId)
                                && let (Some(r1), Some(r2)) = (safe_rect(cur_el), safe_rect(nxt))
                                && (r2.top - r1.top).abs() <= 4
                            {
                                same_line = true;
                            }
                            if !same_line {
                                add_paragraph_break = true;
                            }
                        }
                        stack.push(TextStep::StartMarkdownChild(
                            cur_el.clone(),
                            add_paragraph_break,
                        ));
                    }
                } else {
                    for c in children.into_iter().rev() {
                        stack.push(TextStep::Visit(c, node_is_markdown));
                    }
                }
            }
        }
    }

    normalize_extracted_text(&cur_sb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Accessibility::CUIAutomation8;

    #[test]
    fn uia_property_conditions_construct_on_mta() {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            assert!(hr.is_ok(), "CoInitializeEx failed: {hr:?}");
        }
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _guard = Guard;

        let automation: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .expect("CoCreateInstance CUIAutomation8")
        };
        let walker = unsafe { automation.ControlViewWalker().expect("ControlViewWalker") };
        let ctx = UiaCtx { automation, walker };

        let c_i32 = ctx
            .prop_i32(UIA_ControlTypePropertyId, UIA_WindowControlTypeId.0)
            .expect("prop_i32");
        let c_bstr = ctx
            .prop_bstr(UIA_AutomationIdPropertyId, "RootWebArea")
            .expect("prop_bstr");
        ctx.and_condition(&c_i32, &c_bstr).expect("and_condition");
    }
}
