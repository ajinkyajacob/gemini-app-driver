use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, ToggleState_Indeterminate,
    ToggleState_On, TreeScope_Children, TreeScope_Descendants, UIA_AutomationIdPropertyId,
    UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ClassNamePropertyId,
    UIA_ControlTypePropertyId, UIA_ExpandCollapsePatternId, UIA_HyperlinkControlTypeId,
    UIA_InvokePatternId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_ScrollItemPatternId, UIA_ScrollPatternId,
    UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_WindowControlTypeId,
    IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, ScrollAmount_LargeIncrement,
    ScrollAmount_NoAmount,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, PostMessageW, WM_KEYDOWN, WM_KEYUP,
};

use crate::driver::uia::tree::{
    UiaCtx, element_array_to_vec, find_all_by_control_type, find_button_by_name,
    find_button_by_prefix, find_descendant_by_class, find_first_by_automation_id,
    find_first_by_control_type, find_gemini_window, first_child, get_value, next_sibling,
    safe_class, safe_control_type, safe_hwnd, safe_is_enabled, safe_name, safe_pid,
};
use crate::driver::{MenuItem, ModelOption, ModelsResult, NotebookChatItem, ThinkingInfo};
use crate::error::{DriverError, Result};

pub fn invoke_element(el: &IUIAutomationElement) -> Result<()> {
    unsafe {
        if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
            pat.Invoke()?;
            return Ok(());
        }
        if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            pat.Toggle()?;
            return Ok(());
        }
        if let Ok(pat) =
            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        {
            pat.Select()?;
            return Ok(());
        }
        if let Ok(pat) =
            el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        {
            pat.Expand()?;
            return Ok(());
        }
    }
    Err(DriverError::Other(
        "Element does not support Invoke/Toggle/Select/Expand.".to_string(),
    ))
}

pub fn expand_element(el: &IUIAutomationElement) -> Result<()> {
    unsafe {
        if let Ok(ec) =
            el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        {
            if ec.CurrentExpandCollapseState()? != ExpandCollapseState_Expanded {
                ec.Expand()?;
            }
            return Ok(());
        }
    }
    invoke_element(el)
}

pub fn collapse_element(el: &IUIAutomationElement) {
    unsafe {
        if let Ok(ec) =
            el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            && let Ok(state) = ec.CurrentExpandCollapseState()
            && state != ExpandCollapseState_Collapsed
        {
            let _ = ec.Collapse();
        }
    }
}

pub fn close_open_menus(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
    trigger: Option<&IUIAutomationElement>,
) {
    if let Some(trig) = trigger {
        collapse_element(trig);
    }
    thread::sleep(Duration::from_millis(150));
    if find_first_by_control_type(ctx, doc, UIA_MenuControlTypeId).is_some()
        && let Some(win) = find_gemini_window(ctx, false)
        && let Some(hwnd) = safe_hwnd(&win)
    {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_KEYUP, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn open_model_picker_menu(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
) -> Result<IUIAutomationElement> {
    let find_deadline = Instant::now() + Duration::from_millis(3000);
    let mut picker = find_button_by_prefix(ctx, doc, "Open mode picker");
    while picker.is_none() && Instant::now() < find_deadline {
        thread::sleep(Duration::from_millis(200));
        picker = find_button_by_prefix(ctx, doc, "Open mode picker");
    }
    let picker = picker
        .ok_or_else(|| DriverError::Other("Gemini model picker was not found on the page.".to_string()))?;
    expand_element(&picker)?;
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        if find_first_by_control_type(ctx, doc, UIA_MenuControlTypeId).is_some() {
            return Ok(picker);
        }
        thread::sleep(Duration::from_millis(150));
    }
    Ok(picker)
}

pub fn strip_selected_prefix(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("selected ") {
        raw["selected ".len()..].trim().to_string()
    } else {
        raw.to_string()
    }
}

pub fn read_thinking_from_open_picker(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
    menu: Option<&IUIAutomationElement>,
) -> ThinkingInfo {
    if let Some(m) = menu {
        for mi in find_all_by_control_type(ctx, m, UIA_MenuItemControlTypeId) {
            if safe_name(&mi).eq_ignore_ascii_case("Thinking level") {
                let _ = expand_element(&mi);
                thread::sleep(Duration::from_millis(500));
                break;
            }
        }
    }

    let mut options = Vec::new();
    let mut level = None;
    for r in find_all_by_control_type(ctx, doc, UIA_RadioButtonControlTypeId) {
        let raw = safe_name(&r);
        let clean = strip_selected_prefix(&raw);
        let first_word = clean.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if !matches!(first_word.as_str(), "low" | "medium" | "high") {
            continue;
        }
        if !options.contains(&first_word) {
            options.push(first_word.clone());
        }
        let selected = safe_class(&r).contains("selected")
            || raw.to_ascii_lowercase().starts_with("selected ");
        if selected {
            level = Some(first_word);
        }
    }

    ThinkingInfo { level, options }
}

pub fn read_model_picker_data(ctx: &UiaCtx, doc: &IUIAutomationElement) -> ModelsResult {
    let picker = find_button_by_prefix(ctx, doc, "Open mode picker");
    let pill = picker.and_then(|p| {
        let pname = safe_name(&p);
        let idx = pname.to_ascii_lowercase().find("currently ")?;
        Some(pname[idx + "currently ".len()..].trim().to_string())
    });

    let mut models = Vec::new();
    let mut current = None;
    let menu = find_first_by_control_type(ctx, doc, UIA_MenuControlTypeId);
    if let Some(ref m) = menu {
        for r in find_all_by_control_type(ctx, m, UIA_RadioButtonControlTypeId) {
            let raw = safe_name(&r);
            let cls = safe_class(&r);
            let mut selected =
                cls.contains("selected") || raw.to_ascii_lowercase().starts_with("selected ");
            if !selected
                && let Ok(sel_pat) = unsafe {
                    r.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                }
                && let Ok(b) = unsafe { sel_pat.CurrentIsSelected() }
            {
                selected = b.as_bool();
            }
            let clean = strip_selected_prefix(&raw);
            if selected && current.is_none() {
                current = Some(clean.clone());
            }
            models.push(ModelOption {
                name: clean,
                description: String::new(),
                id: None,
                selected,
            });
        }
    }

    let thinking = read_thinking_from_open_picker(ctx, doc, menu.as_ref());
    ModelsResult {
        current: current.or_else(|| pill.clone()),
        pill,
        models,
        thinking,
    }
}

pub fn open_tools_menu(ctx: &UiaCtx, doc: &IUIAutomationElement) -> Result<IUIAutomationElement> {
    let btn = find_button_by_prefix(ctx, doc, "Upload and tools")
        .ok_or_else(|| DriverError::Other("Gemini tools menu (+ button) was not found.".to_string()))?;
    expand_element(&btn)?;
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        if find_first_by_control_type(ctx, doc, UIA_MenuControlTypeId).is_some() {
            return Ok(btn);
        }
        thread::sleep(Duration::from_millis(150));
    }
    Ok(btn)
}

pub fn read_menu_entries(ctx: &UiaCtx, doc: &IUIAutomationElement) -> Vec<MenuItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    for menu in find_all_by_control_type(ctx, doc, UIA_MenuControlTypeId) {
        let mut child = first_child(ctx, &menu);
        while let Some(c) = child {
            let ct = safe_control_type(&c);
            let name = safe_name(&c).trim().to_string();
            let valid_ct = ct == Some(UIA_MenuItemControlTypeId)
                || ct == Some(UIA_CheckBoxControlTypeId)
                || ct == Some(UIA_ButtonControlTypeId);
            let key = name.to_ascii_lowercase();
            if valid_ct && !name.is_empty() && !seen.contains(&key) {
                seen.insert(key);
                let mut role = if ct == Some(UIA_CheckBoxControlTypeId) {
                    "menuitemcheckbox".to_string()
                } else {
                    "menuitem".to_string()
                };
                let mut checked = None;
                if let Ok(tp) =
                    unsafe { c.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
                    && let Ok(st) = unsafe { tp.CurrentToggleState() }
                {
                    checked = Some(if st == ToggleState_On { "true" } else { "false" }.to_string());
                    role = "menuitemcheckbox".to_string();
                }
                let disabled = if safe_is_enabled(&c) {
                    None
                } else {
                    Some("true".to_string())
                };
                items.push(MenuItem {
                    name,
                    role,
                    checked,
                    disabled,
                });
            }
            child = next_sibling(ctx, &c);
        }
    }

    items
}

pub fn find_tool_candidate(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
    wanted: &str,
) -> Option<IUIAutomationElement> {
    let w_low = wanted.to_ascii_lowercase();
    let mut partial = None;
    for menu in find_all_by_control_type(ctx, doc, UIA_MenuControlTypeId) {
        let mut child = first_child(ctx, &menu);
        while let Some(c) = child {
            let ct = safe_control_type(&c);
            if ct == Some(UIA_CheckBoxControlTypeId)
                || ct == Some(UIA_MenuItemControlTypeId)
                || ct == Some(UIA_ButtonControlTypeId)
            {
                let cname = safe_name(&c).trim().to_string();
                let c_low = cname.to_ascii_lowercase();
                if c_low == w_low {
                    return Some(c);
                }
                if partial.is_none() && c_low.contains(&w_low) {
                    partial = Some(c.clone());
                }
            }
            child = next_sibling(ctx, &c);
        }
    }
    partial
}

pub fn toggle_state_is_on(el: &IUIAutomationElement) -> Result<(bool, bool)> {
    let tp = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            .map_err(|_| {
                DriverError::InvalidInput(format!("\"{}\" is not a toggle.", safe_name(el).trim()))
            })?
    };
    let st = unsafe { tp.CurrentToggleState()? };
    Ok((st == ToggleState_On, st == ToggleState_Indeterminate))
}

pub fn toggle_element(el: &IUIAutomationElement) -> Result<()> {
    let tp = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            .map_err(|_| {
                DriverError::InvalidInput(format!("\"{}\" is not a toggle.", safe_name(el).trim()))
            })?
    };
    unsafe { tp.Toggle()? };
    Ok(())
}

pub fn find_file_dialog(
    ctx: &UiaCtx,
    win: &IUIAutomationElement,
    gemini_pids: &HashSet<u32>,
) -> Option<IUIAutomationElement> {
    if let Ok(win_cond) = ctx.prop_i32(UIA_ControlTypePropertyId, UIA_WindowControlTypeId.0)
        && let Ok(dlg) = unsafe { win.FindFirst(TreeScope_Children, &win_cond) }
        && find_first_by_automation_id(ctx, &dlg, "1148").is_some()
    {
        return Some(dlg);
    }

    // Fallback to top-level #32770 dialogs scoped strictly to Gemini.exe PIDs.
    let root = unsafe { ctx.automation.GetRootElement().ok()? };
    let cls_cond = ctx.prop_bstr(UIA_ClassNamePropertyId, "#32770").ok()?;
    let top = element_array_to_vec(unsafe { root.FindAll(TreeScope_Children, &cls_cond).ok() });
    for c in top {
        let mut owned_by_gemini = false;
        if let Some(hwnd) = safe_hwnd(&c) {
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if gemini_pids.contains(&pid) {
                owned_by_gemini = true;
            }
        } else if let Some(pid) = safe_pid(&c)
            && gemini_pids.contains(&pid)
        {
            owned_by_gemini = true;
        }
        if owned_by_gemini && find_first_by_automation_id(ctx, &c, "1148").is_some() {
            return Some(c);
        }
    }
    None
}

pub fn wait_for_file_dialog(
    ctx: &UiaCtx,
    win: &IUIAutomationElement,
    gemini_pids: &HashSet<u32>,
    timeout_ms: u64,
) -> Option<IUIAutomationElement> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if let Some(dlg) = find_file_dialog(ctx, win, gemini_pids) {
            return Some(dlg);
        }
        thread::sleep(Duration::from_millis(150));
    }
    None
}

pub fn find_open_button_in_dialog(
    ctx: &UiaCtx,
    dlg: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    let btn_cond = ctx.prop_i32(UIA_ControlTypePropertyId, UIA_ButtonControlTypeId.0).ok()?;
    let id_cond = ctx.prop_bstr(UIA_AutomationIdPropertyId, "1").ok()?;
    let and = ctx.and_condition(&btn_cond, &id_cond).ok()?;
    unsafe { dlg.FindFirst(TreeScope_Descendants, &and).ok() }
}

pub fn find_file_edit_in_dialog(
    ctx: &UiaCtx,
    dlg: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    if let (Ok(edit_cond), Ok(id_cond)) = (
        ctx.prop_i32(
            UIA_ControlTypePropertyId,
            windows::Win32::UI::Accessibility::UIA_EditControlTypeId.0,
        ),
        ctx.prop_bstr(UIA_AutomationIdPropertyId, "1148"),
    ) && let Ok(and) = ctx.and_condition(&edit_cond, &id_cond)
        && let Ok(el) = unsafe { dlg.FindFirst(TreeScope_Descendants, &and) }
    {
        return Some(el);
    }
    find_first_by_automation_id(ctx, dlg, "1148")
}

pub fn ensure_sidebar_open(ctx: &UiaCtx, doc: &IUIAutomationElement) {
    let deadline = Instant::now() + Duration::from_millis(5000);
    while Instant::now() < deadline {
        if find_button_by_name(ctx, doc, "Close sidebar").is_some() {
            return;
        }
        if let Some(open_btn) = find_button_by_name(ctx, doc, "Open sidebar") {
            let _ = invoke_element(&open_btn);
            thread::sleep(Duration::from_millis(500));
            return;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

pub fn wait_for_sidebar_links(ctx: &UiaCtx, doc: &IUIAutomationElement, re: &Regex, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        for link in find_all_by_control_type(ctx, doc, UIA_HyperlinkControlTypeId) {
            let val = get_value(&link).unwrap_or_default();
            if re.is_match(&val) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(350));
    }
}

pub fn ensure_notebooks_expanded(ctx: &UiaCtx, doc: &IUIAutomationElement) {
    if let Some(toggle) = find_button_by_name(ctx, doc, "Toggle Notebooks")
        && let Ok(ec) = unsafe {
            toggle.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )
        }
        && let Ok(state) = unsafe { ec.CurrentExpandCollapseState() }
        && state != ExpandCollapseState_Expanded
    {
        let _ = unsafe { ec.Expand() };
        thread::sleep(Duration::from_millis(500));
    }
}

pub fn scroll_sidebar_anchor(ctx: &UiaCtx, anchor: &IUIAutomationElement) -> bool {
    let mut scrolled = false;
    if let Ok(item_pat) = unsafe {
        anchor.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
    } && unsafe { item_pat.ScrollIntoView().is_ok() }
    {
        scrolled = true;
    }

    let mut cur = anchor.clone();
    for _ in 0..8 {
        let Ok(parent) = (unsafe { ctx.walker.GetParentElement(&cur) }) else {
            break;
        };
        if let Ok(scroll_pat) = unsafe {
            parent.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
        } {
            let can_v = unsafe { scroll_pat.CurrentVerticallyScrollable() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            if can_v {
                let moved = unsafe {
                    scroll_pat.SetScrollPercent(-1.0, 100.0).is_ok()
                        || scroll_pat
                            .Scroll(ScrollAmount_NoAmount, ScrollAmount_LargeIncrement)
                            .is_ok()
                };
                if moved {
                    scrolled = true;
                }
                break;
            }
        }
        cur = parent;
    }
    scrolled
}

pub fn read_notebook_chat_rows(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
) -> (Vec<NotebookChatItem>, Vec<IUIAutomationElement>) {
    let mut chats = Vec::new();
    let mut row_elements = Vec::new();
    for el in find_all_by_control_type(ctx, doc, UIA_HyperlinkControlTypeId) {
        if !safe_class(&el).contains("project-chat-row-content") {
            continue;
        }
        let mut title = String::new();
        let mut when = String::new();
        if let Some(title_el) = find_descendant_by_class(ctx, &el, "chat-title") {
            title = safe_name(&title_el).trim().to_string();
        }
        if title.is_empty() {
            title = safe_name(&el).trim().to_string();
        } else {
            let full = safe_name(&el).trim().to_string();
            if full.len() > title.len() && full.starts_with(&title) {
                when = full[title.len()..].trim().to_string();
            }
        }
        row_elements.push(el);
        chats.push(NotebookChatItem { title, when });
    }
    (chats, row_elements)
}

fn notebook_chat_list(ctx: &UiaCtx, doc: &IUIAutomationElement) -> Option<IUIAutomationElement> {
    let mut cur = find_all_by_control_type(ctx, doc, UIA_HyperlinkControlTypeId)
        .into_iter()
        .find(|el| safe_class(el).contains("project-chat-row-content"))?;
    for _ in 0..8 {
        cur = unsafe { ctx.walker.GetParentElement(&cur).ok()? };
        if safe_class(&cur).contains("chat-history") {
            return Some(cur);
        }
    }
    None
}

fn chat_titles(ctx: &UiaCtx, doc: &IUIAutomationElement) -> HashSet<String> {
    read_notebook_chat_rows(ctx, doc)
        .0
        .into_iter()
        .map(|c| format!("{}\u{1f}{}", c.title, c.when))
        .collect()
}

pub fn read_notebook_chats_paged(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
    max_chats: usize,
    deadline: Instant,
) -> (Vec<NotebookChatItem>, Vec<IUIAutomationElement>) {
    let mut rows = read_notebook_chat_rows(ctx, doc);
    let container = notebook_chat_list(ctx, doc);
    let mut seen = chat_titles(ctx, doc);
    let mut idle = 0usize;

    while rows.0.len() < max_chats && Instant::now() < deadline && idle < 3 {
        let before = rows.0.len();
        if let Some(item) = rows.1.last() {
            let _ = scroll_sidebar_anchor(ctx, item);
        } else if let Some(container) = container.as_ref()
            && let Ok(scroll_pat) = unsafe {
                container.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            }
        {
            let _ = unsafe {
                scroll_pat
                    .SetScrollPercent(-1.0, 100.0)
                    .or_else(|_| scroll_pat.Scroll(ScrollAmount_NoAmount, ScrollAmount_LargeIncrement))
            };
        }
        thread::sleep(Duration::from_millis(350));
        rows = read_notebook_chat_rows(ctx, doc);
        let now = chat_titles(ctx, doc);
        idle = if now.len() > seen.len() { 0 } else { idle + 1 };
        seen.extend(now);
        if rows.0.len() <= before && idle >= 3 {
            break;
        }
    }

    rows
}
