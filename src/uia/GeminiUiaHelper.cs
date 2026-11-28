using System;
using System.Collections;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Automation;

namespace GeminiDriverUia
{
    internal static class NativeMethods
    {
        public const int SW_SHOWNOACTIVATE = 4;
        public const int SW_RESTORE = 9;
        public const uint PW_RENDERFULLCONTENT = 2;
        public const uint WM_KEYDOWN = 0x0100;
        public const uint WM_KEYUP = 0x0101;
        public const int VK_RETURN = 0x0D;
        public const int VK_ESCAPE = 0x1B;

        [StructLayout(LayoutKind.Sequential)]
        public struct RECT
        {
            public int Left;
            public int Top;
            public int Right;
            public int Bottom;
        }

        [DllImport("user32.dll")]
        public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);

        [DllImport("user32.dll")]
        public static extern bool IsIconic(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool SetForegroundWindow(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);

        [DllImport("user32.dll")]
        public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

        [DllImport("user32.dll")]
        public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

        [DllImport("user32.dll")]
        public static extern bool SetProcessDPIAware();
    }

    internal static class Program
    {
        private static readonly JavaScriptSerializer Json = new JavaScriptSerializer { MaxJsonLength = int.MaxValue };
        private static readonly TreeWalker Walker = TreeWalker.ControlViewWalker;

        [STAThread]
        public static int Main(string[] args)
        {
            NativeMethods.SetProcessDPIAware();
            Console.InputEncoding = Encoding.UTF8;
            Console.OutputEncoding = Encoding.UTF8;

            if (args.Length > 0 && args[0] == "--stdio")
            {
                string line;
                while ((line = Console.ReadLine()) != null)
                {
                    if (string.IsNullOrWhiteSpace(line)) continue;
                    string response = HandleLine(line);
                    Console.WriteLine(response);
                    Console.Out.Flush();
                }
                return 0;
            }

            string input = Console.In.ReadToEnd();
            if (!string.IsNullOrWhiteSpace(input))
            {
                Console.WriteLine(HandleLine(input.Trim()));
                return 0;
            }

            Console.WriteLine("{\"ok\":false,\"error\":\"No input provided\"}");
            return 1;
        }

        private static string HandleLine(string line)
        {
            object idObj = null;
            try
            {
                Dictionary<string, object> req = Json.Deserialize<Dictionary<string, object>>(line);
                if (req == null) throw new Exception("Invalid JSON request");
                req.TryGetValue("id", out idObj);
                string op = GetString(req, "op");
                Dictionary<string, object> args = null;
                object argsObj;
                if (req.TryGetValue("args", out argsObj) && argsObj is Dictionary<string, object>)
                {
                    args = (Dictionary<string, object>)argsObj;
                }
                else
                {
                    args = new Dictionary<string, object>();
                }

                object result = Dispatch(op, args);
                Dictionary<string, object> resp = new Dictionary<string, object>();
                if (idObj != null) resp["id"] = idObj;
                resp["ok"] = true;
                resp["result"] = result;
                return Json.Serialize(resp);
            }
            catch (Exception ex)
            {
                Dictionary<string, object> resp = new Dictionary<string, object>();
                if (idObj != null) resp["id"] = idObj;
                resp["ok"] = false;
                resp["error"] = ex.Message;
                return Json.Serialize(resp);
            }
        }

        private static object Dispatch(string op, Dictionary<string, object> args)
        {
            switch (op)
            {
                case "probe": return OpProbe();
                case "bring_to_front": return OpBringToFront();
                case "snapshot": return OpSnapshot();
                case "set_prompt": return OpSetPrompt(GetString(args, "text") ?? "");
                case "send_prompt": return OpSendPrompt();
                case "new_chat": return OpNewChat();
                case "set_mode": return OpSetMode(GetString(args, "mode") ?? "");
                case "models": return OpModels();
                case "set_model": return OpSetModel(GetString(args, "name") ?? "");
                case "thinking": return OpThinking();
                case "set_thinking": return OpSetThinking(GetString(args, "level") ?? "");
                case "tools": return OpTools();
                case "set_tool": return OpSetTool(GetString(args, "name") ?? "", GetBool(args, "enabled", true));
                case "attach": return OpAttach(GetStringList(args, "paths"));
                case "conversations": return OpConversations(GetInt(args, "limit", 50));
                case "open_conversation": return OpOpenConversation(GetString(args, "query") ?? "");
                case "notebooks": return OpNotebooks(GetInt(args, "limit", 50));
                case "open_notebook": return OpOpenNotebook(GetString(args, "query") ?? "");
                case "notebook_chats": return OpNotebookChats();
                case "open_notebook_chat": return OpOpenNotebookChat(GetString(args, "title") ?? "");
                case "new_notebook": return OpNewNotebook(GetString(args, "name") ?? "");
                case "rename_notebook": return OpRenameNotebook(GetString(args, "name") ?? "");
                case "delete_notebook": return OpDeleteNotebook();
                case "add_to_notebook": return OpAddToNotebook(GetString(args, "notebook") ?? "");
                case "stop": return OpStop();
                case "screenshot": return OpScreenshot(GetString(args, "path"));
                case "extract_images": return OpExtractImages(GetString(args, "dir"), GetInt(args, "messageIndex", -1));
                default: throw new Exception("Unknown UIA operation: " + op);
            }
        }

        // ---- Window and Document Discovery ----

        private static HashSet<int> GetGeminiPids()
        {
            HashSet<int> pids = new HashSet<int>();
            Process[] procs = Process.GetProcessesByName("Gemini");
            foreach (Process p in procs)
            {
                pids.Add(p.Id);
            }
            return pids;
        }

        private static AutomationElement FindGeminiWindow(bool ensureVisible)
        {
            HashSet<int> pids = GetGeminiPids();
            if (pids.Count == 0) return null;

            AutomationElement root = AutomationElement.RootElement;
            PropertyCondition cond = new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Window);
            AutomationElementCollection wins = root.FindAll(TreeScope.Children, cond);

            AutomationElement best = null;
            foreach (AutomationElement w in wins)
            {
                try
                {
                    if (!pids.Contains(w.Current.ProcessId)) continue;
                    string cls = w.Current.ClassName ?? "";
                    string name = w.Current.Name ?? "";
                    if (cls == "Chrome_WidgetWin_1" && name == "Gemini")
                    {
                        best = w;
                        break;
                    }
                    if (best == null && cls == "Chrome_WidgetWin_1" && !string.IsNullOrEmpty(name))
                    {
                        best = w;
                    }
                }
                catch { }
            }

            if (best != null && ensureVisible)
            {
                IntPtr hwnd = new IntPtr(best.Current.NativeWindowHandle);
                if (hwnd != IntPtr.Zero && NativeMethods.IsIconic(hwnd))
                {
                    NativeMethods.ShowWindow(hwnd, NativeMethods.SW_SHOWNOACTIVATE);
                    Thread.Sleep(350);
                }
            }
            return best;
        }

        private static AutomationElement RequireGeminiWindow(bool ensureVisible)
        {
            AutomationElement win = FindGeminiWindow(ensureVisible);
            if (win == null) throw new Exception("Gemini desktop window was not found.");
            return win;
        }

        private static List<AutomationElement> FindRootDocs(AutomationElement win)
        {
            PropertyCondition docCond = new PropertyCondition(AutomationElement.AutomationIdProperty, "RootWebArea");
            AutomationElementCollection docs = win.FindAll(TreeScope.Descendants, docCond);
            if (docs.Count == 0)
            {
                // First UIA probe wakes Chromium's lazy accessibility tree.
                win.FindFirst(TreeScope.Subtree, Condition.TrueCondition);
                Thread.Sleep(450);
                docs = win.FindAll(TreeScope.Descendants, docCond);
            }
            List<AutomationElement> list = new List<AutomationElement>();
            foreach (AutomationElement d in docs) list.Add(d);
            return list;
        }

        private static string GetValue(AutomationElement el)
        {
            if (el == null) return null;
            object pat;
            if (el.TryGetCurrentPattern(ValuePattern.Pattern, out pat))
            {
                return ((ValuePattern)pat).Current.Value;
            }
            return null;
        }

        private static void SetValue(AutomationElement el, string value)
        {
            object pat;
            if (!el.TryGetCurrentPattern(ValuePattern.Pattern, out pat))
            {
                throw new Exception("Element does not support ValuePattern.");
            }
            ((ValuePattern)pat).SetValue(value);
        }

        private static void Invoke(AutomationElement el)
        {
            object pat;
            if (el.TryGetCurrentPattern(InvokePattern.Pattern, out pat))
            {
                ((InvokePattern)pat).Invoke();
                return;
            }
            if (el.TryGetCurrentPattern(TogglePattern.Pattern, out pat))
            {
                ((TogglePattern)pat).Toggle();
                return;
            }
            if (el.TryGetCurrentPattern(SelectionItemPattern.Pattern, out pat))
            {
                ((SelectionItemPattern)pat).Select();
                return;
            }
            if (el.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out pat))
            {
                ((ExpandCollapsePattern)pat).Expand();
                return;
            }
            throw new Exception("Element does not support Invoke/Toggle/Select/Expand.");
        }

        private static void Expand(AutomationElement el)
        {
            object pat;
            if (!el.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out pat))
            {
                Invoke(el);
                return;
            }
            ExpandCollapsePattern ec = (ExpandCollapsePattern)pat;
            if (ec.Current.ExpandCollapseState != ExpandCollapseState.Expanded)
            {
                ec.Expand();
            }
        }

        private static void Collapse(AutomationElement el)
        {
            object pat;
            if (el.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out pat))
            {
                ExpandCollapsePattern ec = (ExpandCollapsePattern)pat;
                if (ec.Current.ExpandCollapseState != ExpandCollapseState.Collapsed)
                {
                    ec.Collapse();
                }
            }
        }

        private static void FindDocs(AutomationElement win, out AutomationElement geminiDoc, out AutomationElement authDoc, out List<string> targetUrls)
        {
            geminiDoc = null;
            authDoc = null;
            targetUrls = new List<string>();
            List<AutomationElement> docs = FindRootDocs(win);
            foreach (AutomationElement d in docs)
            {
                string url = GetValue(d) ?? "";
                string name = "";
                try { name = d.Current.Name ?? ""; } catch { }
                if (!string.IsNullOrEmpty(url)) targetUrls.Add(url);

                if (url.StartsWith("https://gemini.google.com", StringComparison.OrdinalIgnoreCase))
                {
                    geminiDoc = d;
                }
                else if (url.StartsWith("https://accounts.google.com", StringComparison.OrdinalIgnoreCase) ||
                         url.IndexOf("/sign_in/", StringComparison.OrdinalIgnoreCase) >= 0)
                {
                    authDoc = d;
                }
                else if (geminiDoc == null && name == "Google Gemini")
                {
                    geminiDoc = d;
                }
            }
        }

        private static AutomationElement RequireGeminiDoc()
        {
            AutomationElement win = RequireGeminiWindow(true);
            AutomationElement geminiDoc, authDoc;
            List<string> urls;
            FindDocs(win, out geminiDoc, out authDoc, out urls);
            if (geminiDoc != null) return geminiDoc;
            if (authDoc != null)
            {
                throw new Exception("SIGN_IN_REQUIRED:" + (GetValue(authDoc) ?? ""));
            }
            throw new Exception("No Gemini web document found in Gemini window.");
        }

        // ---- Operations ----

        private static object OpProbe()
        {
            AutomationElement win = FindGeminiWindow(false);
            if (win == null)
            {
                return new Dictionary<string, object>
                {
                    { "found", false },
                    { "docs", new List<object>() },
                };
            }
            IntPtr hwnd = new IntPtr(win.Current.NativeWindowHandle);
            List<AutomationElement> docs = FindRootDocs(win);
            List<object> docList = new List<object>();
            foreach (AutomationElement d in docs)
            {
                docList.Add(new Dictionary<string, object>
                {
                    { "name", SafeName(d) },
                    { "url", GetValue(d) ?? "" },
                });
            }
            return new Dictionary<string, object>
            {
                { "found", true },
                { "pid", win.Current.ProcessId },
                { "hwnd", hwnd.ToInt64() },
                { "isIconic", hwnd != IntPtr.Zero && NativeMethods.IsIconic(hwnd) },
                { "docs", docList },
            };
        }

        private static object OpBringToFront()
        {
            AutomationElement win = RequireGeminiWindow(false);
            IntPtr hwnd = new IntPtr(win.Current.NativeWindowHandle);
            if (hwnd != IntPtr.Zero)
            {
                if (NativeMethods.IsIconic(hwnd)) NativeMethods.ShowWindow(hwnd, NativeMethods.SW_RESTORE);
                NativeMethods.SetForegroundWindow(hwnd);
            }
            return new Dictionary<string, object> { { "ok", true } };
        }

        private static object OpSnapshot()
        {
            AutomationElement win = RequireGeminiWindow(true);
            AutomationElement geminiDoc, authDoc;
            List<string> targetUrls;
            FindDocs(win, out geminiDoc, out authDoc, out targetUrls);

            if (geminiDoc == null)
            {
                string authState = authDoc != null ? "sign-in-required" : "unknown";
                string authUrl = authDoc != null ? (GetValue(authDoc) ?? "") : (targetUrls.Count > 0 ? targetUrls[0] : null);
                return new Dictionary<string, object>
                {
                    { "authState", authState },
                    { "url", authUrl },
                    { "targets", targetUrls },
                    { "conversationId", null },
                    { "notebookId", null },
                    { "editorText", null },
                    { "editorEmpty", null },
                    { "editorPlaceholder", null },
                    { "streaming", false },
                    { "messages", new List<object>() },
                    { "model", null },
                    { "mode", null },
                    { "modeOptions", new List<string>() },
                    { "account", null },
                };
            }

            string url = GetValue(geminiDoc) ?? "https://gemini.google.com/app";
            string convId = null;
            Match cm = Regex.Match(url, @"/app/([0-9a-f]+)", RegexOptions.IgnoreCase);
            if (cm.Success) convId = cm.Groups[1].Value;

            string notebookId = null;
            Match nm = Regex.Match(url, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
            if (nm.Success) notebookId = nm.Groups[1].Value;

            SnapshotScan scan = ScanDocument(geminiDoc);

            return new Dictionary<string, object>
            {
                { "authState", "signed-in" },
                { "url", url },
                { "targets", targetUrls },
                { "conversationId", convId },
                { "notebookId", notebookId },
                { "editorText", scan.EditorText },
                { "editorEmpty", scan.EditorEmpty },
                { "editorPlaceholder", scan.EditorPlaceholder },
                { "streaming", scan.Streaming },
                { "messages", scan.Messages },
                { "model", scan.Model },
                { "mode", scan.Mode },
                { "modeOptions", scan.ModeOptions },
                { "account", scan.Account },
            };
        }

        private class SnapshotScan
        {
            public string Account;
            public string EditorText;
            public bool? EditorEmpty;
            public string EditorPlaceholder;
            public bool Streaming;
            public string Model;
            public string Mode;
            public List<string> ModeOptions = new List<string>();
            public List<object> Messages = new List<object>();
        }

        private static SnapshotScan ScanDocument(AutomationElement doc)
        {
            SnapshotScan scan = new SnapshotScan();
            WalkSnapshot(doc, scan);
            return scan;
        }

        private static void WalkSnapshot(AutomationElement el, SnapshotScan scan)
        {
            if (el == null) return;
            ControlType ct;
            string cls;
            string name;
            try
            {
                ct = el.Current.ControlType;
                cls = el.Current.ClassName ?? "";
                name = el.Current.Name ?? "";
            }
            catch
            {
                return;
            }

            if (ct == ControlType.Hyperlink && name.StartsWith("Google Account:", StringComparison.Ordinal))
            {
                int s = name.IndexOf('(');
                int e = s >= 0 ? name.IndexOf(')', s + 1) : -1;
                if (s >= 0 && e > s) scan.Account = name.Substring(s + 1, e - s - 1);
            }
            else if (ct == ControlType.Edit && (cls.Contains("ql-editor") || scan.EditorText == null))
            {
                bool isBlank = cls.Contains("ql-blank");
                string val = GetValue(el) ?? "";
                if (isBlank)
                {
                    scan.EditorText = "";
                    scan.EditorEmpty = true;
                    scan.EditorPlaceholder = val.Trim();
                }
                else
                {
                    scan.EditorText = val.TrimEnd('\r', '\n');
                    scan.EditorEmpty = string.IsNullOrWhiteSpace(scan.EditorText);
                    scan.EditorPlaceholder = name;
                }
            }
            else if (ct == ControlType.Button)
            {
                if (Regex.IsMatch(name, @"stop (response|generating)", RegexOptions.IgnoreCase))
                {
                    scan.Streaming = true;
                }
                else if (name.StartsWith("Open mode picker", StringComparison.OrdinalIgnoreCase))
                {
                    int idx = name.IndexOf("currently ", StringComparison.OrdinalIgnoreCase);
                    if (idx >= 0) scan.Model = name.Substring(idx + "currently ".Length).Trim();
                }
                else if (cls.Contains("gem-segmented-button-action"))
                {
                    string lower = name.Trim().ToLowerInvariant();
                    if (lower == "chat" || lower == "task")
                    {
                        if (!scan.ModeOptions.Contains(lower)) scan.ModeOptions.Add(lower);
                        object pat;
                        if (el.TryGetCurrentPattern(TogglePattern.Pattern, out pat))
                        {
                            if (((TogglePattern)pat).Current.ToggleState == ToggleState.On)
                            {
                                scan.Mode = lower;
                            }
                        }
                    }
                }
            }
            else if (ct == ControlType.Group && cls.Contains("user-query-bubble-with-background"))
            {
                string text = ExtractText(el, false).Trim();
                scan.Messages.Add(new Dictionary<string, object>
                {
                    { "role", "user" },
                    { "text", text },
                });
                return;
            }
            else if (ct == ControlType.Group && cls.Contains("presented-response-container"))
            {
                AutomationElement md = FindDescendantByClass(el, "markdown-main-panel");
                AutomationElement contentRoot = md ?? el;
                string text = ExtractText(contentRoot, true).Trim();
                List<Dictionary<string, object>> imageDetails = CollectImageDetails(contentRoot);
                List<string> citations = CollectCitations(contentRoot);
                scan.Messages.Add(new Dictionary<string, object>
                {
                    { "role", "model" },
                    { "text", text },
                    { "images", imageDetails.Count },
                    { "imageDetails", imageDetails },
                    { "citations", citations },
                });
                return;
            }

            AutomationElement child = Walker.GetFirstChild(el);
            while (child != null)
            {
                WalkSnapshot(child, scan);
                child = Walker.GetNextSibling(child);
            }
        }

        private static AutomationElement FindDescendantByClass(AutomationElement root, string classPart)
        {
            AutomationElement child = Walker.GetFirstChild(root);
            while (child != null)
            {
                try
                {
                    string cls = child.Current.ClassName ?? "";
                    if (cls.Contains(classPart)) return child;
                }
                catch { }
                AutomationElement found = FindDescendantByClass(child, classPart);
                if (found != null) return found;
                child = Walker.GetNextSibling(child);
            }
            return null;
        }

        private static List<AutomationElement> CollectImages(AutomationElement root)
        {
            List<AutomationElement> list = new List<AutomationElement>();
            AutomationElement child = Walker.GetFirstChild(root);
            while (child != null)
            {
                try
                {
                    string cls = child.Current.ClassName ?? "";
                    ControlType ct = child.Current.ControlType;
                    if (!cls.Contains("cdk-visually-hidden"))
                    {
                        if (ct == ControlType.Image) list.Add(child);
                        else list.AddRange(CollectImages(child));
                    }
                }
                catch { }
                child = Walker.GetNextSibling(child);
            }
            return list;
        }

        private static List<Dictionary<string, object>> CollectImageDetails(AutomationElement root)
        {
            List<Dictionary<string, object>> details = new List<Dictionary<string, object>>();
            foreach (AutomationElement img in CollectImages(root))
            {
                int w = 0, h = 0;
                try
                {
                    System.Windows.Rect r = img.Current.BoundingRectangle;
                    if (!r.IsEmpty)
                    {
                        w = (int)Math.Round(r.Width);
                        h = (int)Math.Round(r.Height);
                    }
                }
                catch { }
                details.Add(new Dictionary<string, object>
                {
                    { "alt", SafeName(img) },
                    { "width", w },
                    { "height", h },
                });
            }
            return details;
        }

        private static List<string> CollectCitations(AutomationElement root)
        {
            List<string> sources = new List<string>();
            HashSet<string> seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (AutomationElement btn in FindAllByControlType(root, ControlType.Button))
            {
                string name = SafeName(btn);
                Match m = Regex.Match(name, @"citations?\s+from\s+(.+?)\.\s*Press Enter", RegexOptions.IgnoreCase);
                if (!m.Success) continue;
                string raw = m.Groups[1].Value;
                string[] parts = Regex.Split(raw, @"\s*,\s*|\s+and\s+");
                foreach (string part in parts)
                {
                    string s = part.Trim();
                    if (!string.IsNullOrEmpty(s) && !seen.Contains(s))
                    {
                        seen.Add(s);
                        sources.Add(s);
                    }
                }
            }
            return sources;
        }

        private static string ExtractText(AutomationElement el, bool isMarkdown)
        {
            StringBuilder sb = new StringBuilder();
            AppendText(el, sb, isMarkdown);
            string raw = sb.ToString().Replace('\u00a0', ' ').Replace("\r\n", "\n").Replace('\r', '\n');
            raw = Regex.Replace(raw, @"[ \t]+\n", "\n");
            raw = Regex.Replace(raw, @"\n{3,}", "\n\n");
            return raw.Trim();
        }

        private static void AppendText(AutomationElement el, StringBuilder sb, bool isMarkdown)
        {
            if (el == null) return;
            ControlType ct;
            string cls;
            string name;
            try
            {
                ct = el.Current.ControlType;
                cls = el.Current.ClassName ?? "";
                name = el.Current.Name ?? "";
            }
            catch
            {
                return;
            }

            if (cls.Contains("cdk-visually-hidden") || cls.Contains("screen-reader")) return;
            if (ct == ControlType.Button) return;

            if (ct == ControlType.Text)
            {
                if (!string.IsNullOrEmpty(name)) sb.Append(name);
                return;
            }

            bool isBlock = ct == ControlType.ListItem || ct == ControlType.List || ct == ControlType.Table ||
                           (ct == ControlType.Group && (cls.Contains("code-block") || cls.Contains("table-content")));
            bool isRow = ct == ControlType.DataItem && Walker.GetFirstChild(el) != null &&
                         SafeControlType(Walker.GetFirstChild(el)) == ControlType.DataItem;

            if (ct == ControlType.DataItem && !isRow)
            {
                string cell = !string.IsNullOrEmpty(name) ? name : ExtractText(el, false);
                if (!string.IsNullOrEmpty(cell))
                {
                    if (sb.Length > 0 && sb[sb.Length - 1] != '\n' && sb[sb.Length - 1] != '|') sb.Append(" | ");
                    sb.Append(cell);
                }
                return;
            }

            if (isBlock || isRow)
            {
                if (sb.Length > 0 && sb[sb.Length - 1] != '\n') sb.Append('\n');
            }

            AutomationElement child = Walker.GetFirstChild(el);
            bool directMarkdownChild = isMarkdown && cls.Contains("markdown-main-panel");
            if (directMarkdownChild)
            {
                List<AutomationElement> children = new List<AutomationElement>();
                while (child != null)
                {
                    children.Add(child);
                    child = Walker.GetNextSibling(child);
                }
                for (int i = 0; i < children.Count; i++)
                {
                    AutomationElement cur = children[i];
                    ControlType curCt = SafeControlType(cur);
                    if (curCt == ControlType.Text && string.IsNullOrWhiteSpace(SafeName(cur))) continue;
                    int beforeLen = sb.Length;
                    AppendText(cur, sb, isMarkdown);
                    if (sb.Length > beforeLen && curCt == ControlType.Text)
                    {
                        // Inline spans (e.g. bold lead-in followed by regular text) share the same Y line.
                        AutomationElement next = null;
                        for (int j = i + 1; j < children.Count; j++)
                        {
                            ControlType nct = SafeControlType(children[j]);
                            if (nct == ControlType.Text && string.IsNullOrWhiteSpace(SafeName(children[j]))) continue;
                            next = children[j];
                            break;
                        }
                        bool sameLine = false;
                        if (next != null && SafeControlType(next) == ControlType.Text)
                        {
                            try
                            {
                                System.Windows.Rect r1 = cur.Current.BoundingRectangle;
                                System.Windows.Rect r2 = next.Current.BoundingRectangle;
                                if (!r1.IsEmpty && !r2.IsEmpty && Math.Abs(r2.Y - r1.Y) <= 4) sameLine = true;
                            }
                            catch { }
                        }
                        if (!sameLine) sb.Append("\n\n");
                    }
                }
            }
            else
            {
                while (child != null)
                {
                    AppendText(child, sb, isMarkdown);
                    child = Walker.GetNextSibling(child);
                }
            }

            if (isBlock || isRow)
            {
                if (sb.Length > 0 && sb[sb.Length - 1] != '\n') sb.Append('\n');
            }
        }

        private static object OpSetPrompt(string text)
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement edit = FindEdit(doc);
            if (edit == null) throw new Exception("Gemini prompt editor was not found.");
            string initialCls = SafeClass(edit);
            if (string.IsNullOrEmpty(text) && initialCls.Contains("ql-blank"))
            {
                return new Dictionary<string, object>
                {
                    { "editorText", "" },
                    { "editorEmpty", true },
                };
            }

            SetValue(edit, text);
            Thread.Sleep(150);
            string cls = SafeClass(edit);
            string val = cls.Contains("ql-blank") ? "" : (GetValue(edit) ?? "");

            if (string.IsNullOrEmpty(text) && !cls.Contains("ql-blank") && !string.IsNullOrWhiteSpace(val))
            {
                for (int i = 0; i < 6; i++)
                {
                    Thread.Sleep(100);
                    cls = SafeClass(edit);
                    if (cls.Contains("ql-blank"))
                    {
                        val = "";
                        break;
                    }
                    val = GetValue(edit) ?? "";
                    if (string.IsNullOrWhiteSpace(val)) break;
                }
            }
            else if (!string.IsNullOrEmpty(text) && (cls.Contains("ql-blank") || string.IsNullOrWhiteSpace(val)))
            {
                for (int i = 0; i < 8; i++)
                {
                    Thread.Sleep(100);
                    cls = SafeClass(edit);
                    if (!cls.Contains("ql-blank"))
                    {
                        val = GetValue(edit) ?? "";
                        if (!string.IsNullOrWhiteSpace(val)) break;
                    }
                }
            }

            return new Dictionary<string, object>
            {
                { "editorText", val },
                { "editorEmpty", cls.Contains("ql-blank") || string.IsNullOrWhiteSpace(val) },
            };
        }

        private static object OpSendPrompt()
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement sendBtn = FindButtonByRegex(doc, @"^send( message)?$");
            if (sendBtn != null)
            {
                Invoke(sendBtn);
                return new Dictionary<string, object> { { "method", "button" } };
            }
            AutomationElement edit = FindEdit(doc);
            if (edit != null)
            {
                try { edit.SetFocus(); } catch { }
                AutomationElement win = RequireGeminiWindow(true);
                IntPtr hwnd = new IntPtr(win.Current.NativeWindowHandle);
                NativeMethods.PostMessage(hwnd, NativeMethods.WM_KEYDOWN, new IntPtr(NativeMethods.VK_RETURN), IntPtr.Zero);
                NativeMethods.PostMessage(hwnd, NativeMethods.WM_KEYUP, new IntPtr(NativeMethods.VK_RETURN), IntPtr.Zero);
                return new Dictionary<string, object> { { "method", "enter" } };
            }
            throw new Exception("Could not find Send message button or editor.");
        }

        private static object OpNewChat()
        {
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            AutomationElement link = FindHyperlinkByUrlRegex(doc, @"^https://gemini\.google\.com/app/?$");
            if (link == null) link = FindHyperlinkByName(doc, "New chat");
            if (link == null) throw new Exception("Could not find the New chat link.");
            Invoke(link);
            return new Dictionary<string, object> { { "ok", true } };
        }

        private static object OpSetMode(string mode)
        {
            string wanted = (mode ?? "").Trim().ToLowerInvariant();
            if (wanted != "chat" && wanted != "task") throw new Exception("mode must be \"chat\" or \"task\"");
            AutomationElement doc = RequireGeminiDoc();

            AutomationElement target = null;
            List<AutomationElement> buttons = FindAllByControlType(doc, ControlType.Button);
            foreach (AutomationElement b in buttons)
            {
                string cls = SafeClass(b);
                if (!cls.Contains("gem-segmented-button-action")) continue;
                if (SafeName(b).Trim().ToLowerInvariant() == wanted)
                {
                    target = b;
                    break;
                }
            }
            if (target == null)
            {
                throw new Exception("Chat/Task mode can only be chosen in a new chat. Start a new chat first.");
            }
            object pat;
            if (target.TryGetCurrentPattern(TogglePattern.Pattern, out pat))
            {
                TogglePattern tp = (TogglePattern)pat;
                if (tp.Current.ToggleState != ToggleState.On) tp.Toggle();
            }
            else
            {
                Invoke(target);
            }
            Thread.Sleep(500);
            return new Dictionary<string, object> { { "mode", wanted } };
        }

        private static AutomationElement OpenModelPickerMenu(AutomationElement doc)
        {
            AutomationElement picker = FindButtonByPrefix(doc, "Open mode picker");
            if (picker == null) throw new Exception("Gemini model picker was not found on the page.");
            Expand(picker);
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(2500);
            while (DateTime.UtcNow < deadline)
            {
                AutomationElement menu = FindFirstByControlType(doc, ControlType.Menu);
                if (menu != null) return picker;
                Thread.Sleep(150);
            }
            return picker;
        }

        private static void CloseOpenMenus(AutomationElement doc, AutomationElement trigger)
        {
            if (trigger != null)
            {
                try { Collapse(trigger); } catch { }
            }
            Thread.Sleep(150);
            if (FindFirstByControlType(doc, ControlType.Menu) != null)
            {
                AutomationElement win = FindGeminiWindow(false);
                if (win != null)
                {
                    IntPtr hwnd = new IntPtr(win.Current.NativeWindowHandle);
                    NativeMethods.PostMessage(hwnd, NativeMethods.WM_KEYDOWN, new IntPtr(NativeMethods.VK_ESCAPE), IntPtr.Zero);
                    NativeMethods.PostMessage(hwnd, NativeMethods.WM_KEYUP, new IntPtr(NativeMethods.VK_ESCAPE), IntPtr.Zero);
                    Thread.Sleep(200);
                }
            }
        }

        private static Dictionary<string, object> ReadModelPickerData(AutomationElement doc)
        {
            AutomationElement picker = FindButtonByPrefix(doc, "Open mode picker");
            string pill = null;
            if (picker != null)
            {
                string pName = SafeName(picker);
                int idx = pName.IndexOf("currently ", StringComparison.OrdinalIgnoreCase);
                if (idx >= 0) pill = pName.Substring(idx + "currently ".Length).Trim();
            }

            List<object> models = new List<object>();
            string current = null;
            AutomationElement menu = FindFirstByControlType(doc, ControlType.Menu);
            if (menu != null)
            {
                List<AutomationElement> radios = FindAllByControlType(menu, ControlType.RadioButton);
                foreach (AutomationElement r in radios)
                {
                    string rawName = SafeName(r);
                    string cls = SafeClass(r);
                    bool selected = cls.Contains("selected") || rawName.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase);
                    object selPat;
                    if (!selected && r.TryGetCurrentPattern(SelectionItemPattern.Pattern, out selPat))
                    {
                        selected = ((SelectionItemPattern)selPat).Current.IsSelected;
                    }
                    string clean = rawName;
                    if (clean.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase))
                    {
                        clean = clean.Substring("Selected ".Length).Trim();
                    }
                    if (selected && current == null) current = clean;
                    models.Add(new Dictionary<string, object>
                    {
                        { "name", clean },
                        { "description", "" },
                        { "id", null },
                        { "selected", selected },
                    });
                }
            }

            Dictionary<string, object> thinking = ReadThinkingFromOpenPicker(doc, menu);
            return new Dictionary<string, object>
            {
                { "current", current ?? pill },
                { "pill", pill },
                { "models", models },
                { "thinking", thinking },
            };
        }

        private static Dictionary<string, object> ReadThinkingFromOpenPicker(AutomationElement doc, AutomationElement menu)
        {
            if (menu != null)
            {
                List<AutomationElement> menuItems = FindAllByControlType(menu, ControlType.MenuItem);
                foreach (AutomationElement mi in menuItems)
                {
                    if (SafeName(mi).Equals("Thinking level", StringComparison.OrdinalIgnoreCase))
                    {
                        Expand(mi);
                        Thread.Sleep(500);
                        break;
                    }
                }
            }

            List<string> options = new List<string>();
            string level = null;
            List<AutomationElement> allRadios = FindAllByControlType(doc, ControlType.RadioButton);
            foreach (AutomationElement r in allRadios)
            {
                string raw = SafeName(r);
                string clean = raw.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase)
                    ? raw.Substring("Selected ".Length).Trim()
                    : raw;
                Match m = Regex.Match(clean, @"^(Low|Medium|High)\b", RegexOptions.IgnoreCase);
                if (!m.Success) continue;
                string opt = m.Groups[1].Value.ToLowerInvariant();
                if (!options.Contains(opt)) options.Add(opt);
                bool selected = SafeClass(r).Contains("selected") || raw.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase);
                if (selected) level = opt;
            }

            return new Dictionary<string, object>
            {
                { "level", level },
                { "options", options },
            };
        }

        private static object OpModels()
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement picker = OpenModelPickerMenu(doc);
            try
            {
                return ReadModelPickerData(doc);
            }
            finally
            {
                CloseOpenMenus(doc, picker);
            }
        }

        private static object OpSetModel(string name)
        {
            string wanted = (name ?? "").Trim();
            if (string.IsNullOrEmpty(wanted)) throw new Exception("model name is required");
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement picker = OpenModelPickerMenu(doc);
            try
            {
                AutomationElement menu = FindFirstByControlType(doc, ControlType.Menu);
                if (menu == null) throw new Exception("Gemini model menu did not open.");
                List<AutomationElement> radios = FindAllByControlType(menu, ControlType.RadioButton);
                AutomationElement exact = null;
                AutomationElement partial = null;
                List<string> available = new List<string>();
                foreach (AutomationElement r in radios)
                {
                    string raw = SafeName(r);
                    string clean = raw.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase)
                        ? raw.Substring("Selected ".Length).Trim()
                        : raw;
                    available.Add(clean);
                    if (clean.Equals(wanted, StringComparison.OrdinalIgnoreCase)) exact = r;
                    else if (partial == null && (clean.IndexOf(wanted, StringComparison.OrdinalIgnoreCase) >= 0 || wanted.IndexOf(clean, StringComparison.OrdinalIgnoreCase) >= 0))
                    {
                        partial = r;
                    }
                }
                AutomationElement target = exact ?? partial;
                if (target == null)
                {
                    throw new Exception("Unknown model \"" + wanted + "\". Available: " + string.Join(", ", available.ToArray()));
                }
                Invoke(target);
                Thread.Sleep(700);
            }
            finally
            {
                CloseOpenMenus(doc, picker);
            }

            AutomationElement picker2 = OpenModelPickerMenu(doc);
            try
            {
                Dictionary<string, object> info = ReadModelPickerData(doc);
                return new Dictionary<string, object>
                {
                    { "model", info["current"] },
                    { "requested", wanted },
                };
            }
            finally
            {
                CloseOpenMenus(doc, picker2);
            }
        }

        private static object OpThinking()
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement picker = OpenModelPickerMenu(doc);
            try
            {
                AutomationElement menu = FindFirstByControlType(doc, ControlType.Menu);
                return ReadThinkingFromOpenPicker(doc, menu);
            }
            finally
            {
                CloseOpenMenus(doc, picker);
            }
        }

        private static object OpSetThinking(string level)
        {
            string wanted = (level ?? "").Trim().ToLowerInvariant();
            if (wanted != "low" && wanted != "medium" && wanted != "high")
            {
                throw new Exception("thinking level must be \"low\", \"medium\" or \"high\"");
            }
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement picker = OpenModelPickerMenu(doc);
            try
            {
                AutomationElement menu = FindFirstByControlType(doc, ControlType.Menu);
                if (menu != null)
                {
                    foreach (AutomationElement mi in FindAllByControlType(menu, ControlType.MenuItem))
                    {
                        if (SafeName(mi).Equals("Thinking level", StringComparison.OrdinalIgnoreCase))
                        {
                            Expand(mi);
                            Thread.Sleep(500);
                            break;
                        }
                    }
                }

                AutomationElement target = null;
                foreach (AutomationElement r in FindAllByControlType(doc, ControlType.RadioButton))
                {
                    string raw = SafeName(r);
                    string clean = raw.StartsWith("Selected ", StringComparison.OrdinalIgnoreCase)
                        ? raw.Substring("Selected ".Length).Trim()
                        : raw;
                    if (Regex.IsMatch(clean, @"^" + Regex.Escape(wanted) + @"\b", RegexOptions.IgnoreCase))
                    {
                        target = r;
                        break;
                    }
                }
                if (target == null) throw new Exception("Unknown thinking level \"" + level + "\".");
                Invoke(target);
                Thread.Sleep(600);
            }
            finally
            {
                CloseOpenMenus(doc, picker);
            }
            return OpThinking();
        }

        private static AutomationElement OpenToolsMenu(AutomationElement doc)
        {
            AutomationElement btn = FindButtonByPrefix(doc, "Upload and tools");
            if (btn == null) throw new Exception("Gemini tools menu (+ button) was not found.");
            Expand(btn);
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(2500);
            while (DateTime.UtcNow < deadline)
            {
                if (FindFirstByControlType(doc, ControlType.Menu) != null) return btn;
                Thread.Sleep(150);
            }
            return btn;
        }

        private static List<Dictionary<string, object>> ReadMenuEntries(AutomationElement doc)
        {
            List<Dictionary<string, object>> items = new List<Dictionary<string, object>>();
            HashSet<string> seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (AutomationElement menu in FindAllByControlType(doc, ControlType.Menu))
            {
                AutomationElement child = Walker.GetFirstChild(menu);
                while (child != null)
                {
                    ControlType ct = SafeControlType(child);
                    string name = SafeName(child).Trim();
                    if ((ct == ControlType.MenuItem || ct == ControlType.CheckBox || ct == ControlType.Button) &&
                        !string.IsNullOrEmpty(name) && !seen.Contains(name))
                    {
                        seen.Add(name);
                        string role = ct == ControlType.CheckBox ? "menuitemcheckbox" : "menuitem";
                        string checkedVal = null;
                        object tPat;
                        if (child.TryGetCurrentPattern(TogglePattern.Pattern, out tPat))
                        {
                            checkedVal = ((TogglePattern)tPat).Current.ToggleState == ToggleState.On ? "true" : "false";
                            role = "menuitemcheckbox";
                        }
                        items.Add(new Dictionary<string, object>
                        {
                            { "name", name },
                            { "role", role },
                            { "checked", checkedVal },
                            { "disabled", child.Current.IsEnabled ? null : "true" },
                        });
                    }
                    child = Walker.GetNextSibling(child);
                }
            }
            return items;
        }

        private static object OpTools()
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement trigger = OpenToolsMenu(doc);
            try
            {
                Thread.Sleep(400);
                List<Dictionary<string, object>> tools = ReadMenuEntries(doc);
                List<Dictionary<string, object>> moreTools = new List<Dictionary<string, object>>();
                foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
                {
                    if (SafeName(mi).Equals("More tools", StringComparison.OrdinalIgnoreCase))
                    {
                        Expand(mi);
                        Thread.Sleep(500);
                        List<Dictionary<string, object>> all = ReadMenuEntries(doc);
                        foreach (Dictionary<string, object> entry in all)
                        {
                            string ename = (string)entry["name"];
                            bool exists = false;
                            foreach (Dictionary<string, object> t in tools)
                            {
                                if (string.Equals((string)t["name"], ename, StringComparison.OrdinalIgnoreCase))
                                {
                                    exists = true;
                                    break;
                                }
                            }
                            if (!exists) moreTools.Add(entry);
                        }
                        break;
                    }
                }
                return new Dictionary<string, object>
                {
                    { "tools", tools },
                    { "moreTools", moreTools },
                };
            }
            finally
            {
                CloseOpenMenus(doc, trigger);
            }
        }

        private static object OpSetTool(string name, bool enabled)
        {
            string wanted = (name ?? "").Trim();
            if (string.IsNullOrEmpty(wanted)) throw new Exception("tool name is required");
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement trigger = OpenToolsMenu(doc);
            try
            {
                Thread.Sleep(400);
                AutomationElement target = FindToolCandidate(doc, wanted);
                if (target == null)
                {
                    foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
                    {
                        if (SafeName(mi).Equals("More tools", StringComparison.OrdinalIgnoreCase))
                        {
                            Expand(mi);
                            Thread.Sleep(500);
                            break;
                        }
                    }
                    target = FindToolCandidate(doc, wanted);
                }
                if (target == null)
                {
                    List<Dictionary<string, object>> entries = ReadMenuEntries(doc);
                    List<string> names = new List<string>();
                    foreach (Dictionary<string, object> e in entries) names.Add((string)e["name"]);
                    throw new Exception("Unknown tool \"" + wanted + "\". Available: " + string.Join(", ", names.ToArray()));
                }

                string targetName = SafeName(target).Trim();
                object tPat;
                if (!target.TryGetCurrentPattern(TogglePattern.Pattern, out tPat))
                {
                    throw new Exception("\"" + targetName + "\" is not a toggle.");
                }
                TogglePattern tp = (TogglePattern)tPat;
                bool currentlyOn = tp.Current.ToggleState == ToggleState.On;
                if (currentlyOn != enabled)
                {
                    tp.Toggle();
                    Thread.Sleep(600);
                }

                // Toggling a tool may auto-close the menu in Gemini (leaving ToggleState Indeterminate);
                // re-open and re-read from the live menu item to verify state.
                bool finalOn = enabled;
                bool needsReopen = FindFirstByControlType(doc, ControlType.Menu) == null;
                if (!needsReopen)
                {
                    try
                    {
                        ToggleState st = tp.Current.ToggleState;
                        if (st == ToggleState.Indeterminate) needsReopen = true;
                        else finalOn = st == ToggleState.On;
                    }
                    catch
                    {
                        needsReopen = true;
                    }
                }
                if (needsReopen)
                {
                    trigger = OpenToolsMenu(doc);
                    Thread.Sleep(400);
                    AutomationElement refreshed = FindToolCandidate(doc, targetName);
                    if (refreshed == null)
                    {
                        foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
                        {
                            if (SafeName(mi).Equals("More tools", StringComparison.OrdinalIgnoreCase))
                            {
                                Expand(mi);
                                Thread.Sleep(500);
                                break;
                            }
                        }
                        refreshed = FindToolCandidate(doc, targetName);
                    }
                    object rPat;
                    if (refreshed != null && refreshed.TryGetCurrentPattern(TogglePattern.Pattern, out rPat))
                    {
                        finalOn = ((TogglePattern)rPat).Current.ToggleState == ToggleState.On;
                    }
                }
                return new Dictionary<string, object>
                {
                    { "tool", targetName },
                    { "enabled", finalOn },
                };
            }
            finally
            {
                CloseOpenMenus(doc, trigger);
            }
        }

        private static AutomationElement FindToolCandidate(AutomationElement doc, string wanted)
        {
            AutomationElement partial = null;
            foreach (AutomationElement menu in FindAllByControlType(doc, ControlType.Menu))
            {
                AutomationElement child = Walker.GetFirstChild(menu);
                while (child != null)
                {
                    ControlType ct = SafeControlType(child);
                    if (ct == ControlType.CheckBox || ct == ControlType.MenuItem || ct == ControlType.Button)
                    {
                        string cname = SafeName(child).Trim();
                        if (cname.Equals(wanted, StringComparison.OrdinalIgnoreCase)) return child;
                        if (partial == null && cname.IndexOf(wanted, StringComparison.OrdinalIgnoreCase) >= 0) partial = child;
                    }
                    child = Walker.GetNextSibling(child);
                }
            }
            return partial;
        }

        private static object OpAttach(List<string> paths)
        {
            if (paths.Count == 0) throw new Exception("No files to attach.");
            foreach (string p in paths)
            {
                if (!File.Exists(p)) throw new Exception("File not found: " + p);
            }

            AutomationElement win = RequireGeminiWindow(true);
            AutomationElement doc = RequireGeminiDoc();

            foreach (string filePath in paths)
            {
                AutomationElement trigger = OpenToolsMenu(doc);
                AutomationElement uploadItem = null;
                DateTime menuDeadline = DateTime.UtcNow.AddMilliseconds(2500);
                while (DateTime.UtcNow < menuDeadline)
                {
                    Thread.Sleep(200);
                    foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
                    {
                        if (SafeName(mi).StartsWith("Upload files", StringComparison.OrdinalIgnoreCase))
                        {
                            uploadItem = mi;
                            break;
                        }
                    }
                    if (uploadItem != null) break;
                    if (FindFirstByControlType(doc, ControlType.Menu) == null)
                    {
                        trigger = OpenToolsMenu(doc);
                    }
                }
                if (uploadItem == null)
                {
                    CloseOpenMenus(doc, trigger);
                    throw new Exception("Upload files menu item was not found.");
                }
                Invoke(uploadItem);

                AutomationElement dlg = WaitForFileDialog(win, 6000);
                if (dlg == null) throw new Exception("Windows file picker dialog did not appear.");

                AutomationElement fileEdit = dlg.FindFirst(
                    TreeScope.Descendants,
                    new AndCondition(
                        new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Edit),
                        new PropertyCondition(AutomationElement.AutomationIdProperty, "1148")
                    )
                ) ?? dlg.FindFirst(
                    TreeScope.Descendants,
                    new PropertyCondition(AutomationElement.AutomationIdProperty, "1148")
                );
                if (fileEdit == null)
                {
                    throw new Exception("File name edit box was not found in Open dialog.");
                }
                SetValue(fileEdit, filePath);
                Thread.Sleep(200);

                AutomationElement openBtn = dlg.FindFirst(
                    TreeScope.Descendants,
                    new AndCondition(
                        new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button),
                        new PropertyCondition(AutomationElement.AutomationIdProperty, "1")
                    )
                );
                if (openBtn == null) throw new Exception("Open button was not found in file dialog.");
                Invoke(openBtn);

                DateTime closeDeadline = DateTime.UtcNow.AddMilliseconds(5000);
                bool closed = false;
                while (DateTime.UtcNow < closeDeadline)
                {
                    if (FindFileDialog(win) == null)
                    {
                        closed = true;
                        break;
                    }
                    Thread.Sleep(150);
                }
                if (!closed)
                {
                    throw new Exception("Windows file picker dialog did not close for " + filePath);
                }
                Thread.Sleep(500);
            }

            return new Dictionary<string, object>
            {
                { "uploaded", paths.Count },
                { "files", paths },
            };
        }

        private static AutomationElement FindFileDialog(AutomationElement win)
        {
            AutomationElement dlg = win.FindFirst(
                TreeScope.Children,
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Window)
            );
            if (dlg != null)
            {
                AutomationElement f = dlg.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.AutomationIdProperty, "1148"));
                if (f != null) return dlg;
            }
            AutomationElementCollection top = AutomationElement.RootElement.FindAll(
                TreeScope.Children,
                new PropertyCondition(AutomationElement.ClassNameProperty, "#32770")
            );
            foreach (AutomationElement c in top)
            {
                AutomationElement f = c.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.AutomationIdProperty, "1148"));
                if (f != null) return c;
            }
            return null;
        }

        private static AutomationElement WaitForFileDialog(AutomationElement win, int timeoutMs)
        {
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(timeoutMs);
            while (DateTime.UtcNow < deadline)
            {
                AutomationElement dlg = FindFileDialog(win);
                if (dlg != null) return dlg;
                Thread.Sleep(150);
            }
            return null;
        }

        private static void EnsureSidebarOpen(AutomationElement doc)
        {
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(5000);
            while (DateTime.UtcNow < deadline)
            {
                if (FindButtonByName(doc, "Close sidebar") != null) return;
                AutomationElement openBtn = FindButtonByName(doc, "Open sidebar");
                if (openBtn != null)
                {
                    Invoke(openBtn);
                    Thread.Sleep(500);
                    return;
                }
                Thread.Sleep(250);
            }
        }

        private static void WaitForSidebarLinks(AutomationElement doc, string urlPattern, int timeoutMs)
        {
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(timeoutMs);
            while (DateTime.UtcNow < deadline)
            {
                foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
                {
                    string val = GetValue(link) ?? "";
                    if (Regex.IsMatch(val, urlPattern, RegexOptions.IgnoreCase)) return;
                }
                Thread.Sleep(350);
            }
        }

        private static bool ScrollSidebarAnchor(AutomationElement anchor)
        {
            if (anchor == null) return false;
            bool scrolled = false;
            object itemPat;
            if (anchor.TryGetCurrentPattern(ScrollItemPattern.Pattern, out itemPat))
            {
                try
                {
                    ((ScrollItemPattern)itemPat).ScrollIntoView();
                    scrolled = true;
                }
                catch { }
            }
            TreeWalker walker = TreeWalker.ControlViewWalker;
            AutomationElement cur = anchor;
            for (int i = 0; i < 8 && cur != null; i++)
            {
                AutomationElement parent = null;
                try { parent = walker.GetParent(cur); } catch { break; }
                if (parent == null) break;
                object scrollPat;
                if (parent.TryGetCurrentPattern(ScrollPattern.Pattern, out scrollPat))
                {
                    try
                    {
                        ScrollPattern sp = (ScrollPattern)scrollPat;
                        if (sp.Current.VerticallyScrollable)
                        {
                            try { sp.SetScrollPercent(ScrollPattern.NoScroll, 100.0); scrolled = true; }
                            catch
                            {
                                sp.Scroll(ScrollAmount.NoAmount, ScrollAmount.LargeIncrement);
                                scrolled = true;
                            }
                            break;
                        }
                    }
                    catch { }
                }
                cur = parent;
            }
            return scrolled;
        }

        private static void WaitForMoreConvLinks(AutomationElement doc, HashSet<string> prevSeen, int timeoutMs)
        {
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(timeoutMs);
            while (DateTime.UtcNow < deadline)
            {
                Thread.Sleep(200);
                foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
                {
                    string val = GetValue(link) ?? "";
                    Match m = Regex.Match(val, @"^https://gemini\.google\.com/app/([0-9a-f]+)", RegexOptions.IgnoreCase);
                    if (m.Success && !prevSeen.Contains(m.Groups[1].Value) && !string.IsNullOrEmpty(SafeName(link).Trim()))
                    {
                        return;
                    }
                }
            }
        }

        private static object OpConversations(int limit)
        {
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/app/[0-9a-f]+", 5000);
            List<object> items = new List<object>();
            HashSet<string> seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            int idleScrolls = 0;
            DateTime deadline = DateTime.UtcNow.AddSeconds(180);

            for (int pass = 0; pass < 200; pass++)
            {
                int added = 0;
                AutomationElement lastLink = null;
                foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
                {
                    string val = GetValue(link) ?? "";
                    Match m = Regex.Match(val, @"^https://gemini\.google\.com(/app/([0-9a-f]+))", RegexOptions.IgnoreCase);
                    if (!m.Success) continue;
                    string href = m.Groups[1].Value;
                    string id = m.Groups[2].Value;
                    string title = SafeName(link).Trim();
                    if (string.IsNullOrEmpty(title)) continue;
                    lastLink = link;
                    if (seen.Contains(id)) continue;
                    seen.Add(id);
                    items.Add(new Dictionary<string, object>
                    {
                        { "id", id },
                        { "title", title },
                        { "href", href },
                    });
                    added++;
                    if (items.Count >= limit) break;
                }
                if (items.Count >= limit || DateTime.UtcNow >= deadline) break;
                if (pass > 0 && added == 0)
                {
                    idleScrolls++;
                    if (idleScrolls >= 3) break;
                }
                else
                {
                    idleScrolls = 0;
                }
                if (lastLink == null || !ScrollSidebarAnchor(lastLink)) break;
                WaitForMoreConvLinks(doc, seen, 2200);
            }
            return new Dictionary<string, object> { { "conversations", items } };
        }

        private static object OpOpenConversation(string query)
        {
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/app/[0-9a-f]+", 5000);
            string needle = (query ?? "").Trim().ToLowerInvariant();
            bool isIdQuery = needle.Length >= 8 && Regex.IsMatch(needle, "^[0-9a-f]+$");

            HashSet<string> seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            List<string> sample = new List<string>();
            AutomationElement byId = null, exact = null, partial = null;
            int idleScrolls = 0;
            DateTime deadline = DateTime.UtcNow.AddSeconds(180);

            for (int pass = 0; pass < 200; pass++)
            {
                int added = 0;
                AutomationElement lastLink = null;
                foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
                {
                    string val = GetValue(link) ?? "";
                    Match m = Regex.Match(val, @"^https://gemini\.google\.com/app/([0-9a-f]+)", RegexOptions.IgnoreCase);
                    if (!m.Success) continue;
                    string id = m.Groups[1].Value;
                    string title = SafeName(link).Trim();
                    if (string.IsNullOrEmpty(title)) continue;
                    lastLink = link;
                    if (seen.Add(id))
                    {
                        added++;
                        if (sample.Count < 10) sample.Add("- " + title + " (" + id + ")");
                    }
                    if (id.Equals(needle, StringComparison.OrdinalIgnoreCase))
                    {
                        byId = link;
                        break;
                    }
                    else if (exact == null && title.Equals(needle, StringComparison.OrdinalIgnoreCase)) exact = link;
                    else if (partial == null && title.ToLowerInvariant().Contains(needle)) partial = link;
                }
                if (byId != null || (!isIdQuery && (exact != null || partial != null)) || DateTime.UtcNow >= deadline) break;
                if (pass > 0 && added == 0)
                {
                    idleScrolls++;
                    if (idleScrolls >= 3) break;
                }
                else
                {
                    idleScrolls = 0;
                }
                if (lastLink == null || !ScrollSidebarAnchor(lastLink)) break;
                WaitForMoreConvLinks(doc, seen, 2200);
            }

            AutomationElement target = byId ?? exact ?? partial;
            if (target == null)
            {
                throw new Exception("No conversation matched \"" + query + "\". Some available conversations:\n" + string.Join("\n", sample.ToArray()));
            }
            string targetUrl = GetValue(target) ?? "";
            string targetTitle = SafeName(target).Trim();
            Match tm = Regex.Match(targetUrl, @"(/app/([0-9a-f]+))", RegexOptions.IgnoreCase);
            Invoke(target);
            return new Dictionary<string, object>
            {
                { "id", tm.Success ? tm.Groups[2].Value : "" },
                { "title", targetTitle },
                { "href", tm.Success ? tm.Groups[1].Value : "" },
            };
        }

        private static void EnsureNotebooksExpanded(AutomationElement doc)
        {
            AutomationElement toggle = FindButtonByName(doc, "Toggle Notebooks");
            if (toggle != null)
            {
                object pat;
                if (toggle.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out pat))
                {
                    ExpandCollapsePattern ec = (ExpandCollapsePattern)pat;
                    if (ec.Current.ExpandCollapseState != ExpandCollapseState.Expanded)
                    {
                        ec.Expand();
                        Thread.Sleep(500);
                    }
                }
            }
        }

        private static object OpNotebooks(int limit)
        {
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/app/[0-9a-f]+", 5000);
            EnsureNotebooksExpanded(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/notebook/[0-9a-f-]{36}$", 4000);

            string currentUrl = GetValue(doc) ?? "";
            Match cm = Regex.Match(currentUrl, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
            string currentNotebook = cm.Success ? cm.Groups[1].Value : null;

            List<object> items = new List<object>();
            HashSet<string> seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
            {
                string val = GetValue(link) ?? "";
                Match m = Regex.Match(val, @"^https://gemini\.google\.com(/notebook/([0-9a-f-]{36}))$", RegexOptions.IgnoreCase);
                if (!m.Success) continue;
                string href = m.Groups[1].Value;
                string id = m.Groups[2].Value;
                if (seen.Contains(id)) continue;
                string title = SafeName(link).Trim();
                if (string.IsNullOrEmpty(title)) continue;
                seen.Add(id);
                items.Add(new Dictionary<string, object>
                {
                    { "id", id },
                    { "title", title },
                    { "href", href },
                });
                if (items.Count >= limit) break;
            }
            return new Dictionary<string, object>
            {
                { "currentNotebook", currentNotebook },
                { "notebooks", items },
            };
        }

        private static object OpOpenNotebook(string query)
        {
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/app/[0-9a-f]+", 5000);
            EnsureNotebooksExpanded(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/notebook/[0-9a-f-]{36}$", 4000);
            string needle = (query ?? "").Trim().ToLowerInvariant();

            List<string> sample = new List<string>();
            AutomationElement byId = null, exact = null, partial = null;
            foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
            {
                string val = GetValue(link) ?? "";
                Match m = Regex.Match(val, @"^https://gemini\.google\.com/notebook/([0-9a-f-]{36})$", RegexOptions.IgnoreCase);
                if (!m.Success) continue;
                string id = m.Groups[1].Value;
                string title = SafeName(link).Trim();
                if (string.IsNullOrEmpty(title)) continue;
                if (sample.Count < 10) sample.Add("- " + title + " (" + id + ")");
                if (id.Equals(needle, StringComparison.OrdinalIgnoreCase)) byId = link;
                else if (exact == null && title.Equals(needle, StringComparison.OrdinalIgnoreCase)) exact = link;
                else if (partial == null && title.ToLowerInvariant().Contains(needle)) partial = link;
            }

            AutomationElement target = byId ?? exact ?? partial;
            if (target != null)
            {
                string url = GetValue(target) ?? "";
                string targetTitle = SafeName(target).Trim();
                Match tm = Regex.Match(url, @"(/notebook/([0-9a-f-]{36}))$", RegexOptions.IgnoreCase);
                Invoke(target);
                return new Dictionary<string, object>
                {
                    { "id", tm.Success ? tm.Groups[2].Value : "" },
                    { "title", targetTitle },
                    { "href", tm.Success ? tm.Groups[1].Value : "" },
                };
            }

            // Fallback: when >3 notebooks exist, Gemini collapses older ones behind "All notebooks" (/notebooks/view).
            AutomationElement allNb = FindHyperlinkByName(doc, "All notebooks");
            if (allNb != null)
            {
                Invoke(allNb);
                DateTime waitDeadline = DateTime.UtcNow.AddSeconds(6);
                List<AutomationElement> cards = new List<AutomationElement>();
                while (DateTime.UtcNow < waitDeadline)
                {
                    Thread.Sleep(250);
                    foreach (AutomationElement g in FindAllByControlType(doc, ControlType.Group))
                    {
                        if (SafeClass(g).Contains("project-card")) cards.Add(g);
                    }
                    if (cards.Count > 0) break;
                }
                AutomationElement exactCard = null, partialCard = null;
                string exactTitle = "", partialTitle = "";
                HashSet<string> seenCards = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                for (int pass = 0; pass < 20; pass++)
                {
                    cards.Clear();
                    int added = 0;
                    foreach (AutomationElement g in FindAllByControlType(doc, ControlType.Group))
                    {
                        if (SafeClass(g).Contains("project-card")) cards.Add(g);
                    }
                    foreach (AutomationElement card in cards)
                    {
                        string cardTitle = "";
                        foreach (AutomationElement txt in FindAllByControlType(card, ControlType.Text))
                        {
                            string tn = SafeName(txt).Trim();
                            if (string.IsNullOrEmpty(tn)) continue;
                            if (Regex.IsMatch(tn, @"^\d+\s+sources?$", RegexOptions.IgnoreCase)) continue;
                            cardTitle = tn;
                        }
                        if (string.IsNullOrEmpty(cardTitle)) continue;
                        if (seenCards.Add(cardTitle)) added++;
                        if (sample.Count < 15 && !sample.Contains("- " + cardTitle)) sample.Add("- " + cardTitle);
                        if (exactCard == null && cardTitle.Equals(needle, StringComparison.OrdinalIgnoreCase))
                        {
                            exactCard = card;
                            exactTitle = cardTitle;
                        }
                        else if (partialCard == null && cardTitle.ToLowerInvariant().Contains(needle))
                        {
                            partialCard = card;
                            partialTitle = cardTitle;
                        }
                    }
                    if (exactCard != null || partialCard != null) break;
                    if (pass > 0 && added == 0) break;
                    if (cards.Count == 0 || !ScrollSidebarAnchor(cards[cards.Count - 1])) break;
                    Thread.Sleep(500);
                }

                AutomationElement chosenCard = exactCard ?? partialCard;
                string chosenTitle = exactCard != null ? exactTitle : partialTitle;
                if (chosenCard != null)
                {
                    object sp;
                    if (chosenCard.TryGetCurrentPattern(ScrollItemPattern.Pattern, out sp))
                    {
                        try { ((ScrollItemPattern)sp).ScrollIntoView(); Thread.Sleep(250); } catch { }
                    }
                    Invoke(chosenCard);
                    DateTime navDeadline = DateTime.UtcNow.AddSeconds(8);
                    while (DateTime.UtcNow < navDeadline)
                    {
                        Thread.Sleep(250);
                        string curUrl = GetValue(doc) ?? "";
                        Match nm = Regex.Match(curUrl, @"(/notebook/([0-9a-f-]{36}))", RegexOptions.IgnoreCase);
                        if (nm.Success)
                        {
                            return new Dictionary<string, object>
                            {
                                { "id", nm.Groups[2].Value },
                                { "title", chosenTitle },
                                { "href", nm.Groups[1].Value },
                            };
                        }
                    }
                }
            }

            throw new Exception("No notebook matched \"" + query + "\". Some notebooks:\n" + string.Join("\n", sample.ToArray()));
        }

        private static List<Dictionary<string, object>> ReadNotebookChatRows(AutomationElement doc, out List<AutomationElement> rowElements)
        {
            List<Dictionary<string, object>> chats = new List<Dictionary<string, object>>();
            rowElements = new List<AutomationElement>();
            foreach (AutomationElement el in FindAllByControlType(doc, ControlType.Hyperlink))
            {
                if (!SafeClass(el).Contains("project-chat-row-content")) continue;
                string title = "";
                string when = "";
                AutomationElement titleEl = FindDescendantByClass(el, "chat-title");
                if (titleEl != null) title = SafeName(titleEl).Trim();
                if (string.IsNullOrEmpty(title)) title = SafeName(el).Trim();
                else
                {
                    string full = SafeName(el).Trim();
                    if (full.Length > title.Length && full.StartsWith(title, StringComparison.Ordinal))
                    {
                        when = full.Substring(title.Length).Trim();
                    }
                }
                rowElements.Add(el);
                chats.Add(new Dictionary<string, object>
                {
                    { "title", title },
                    { "when", when },
                });
            }
            return chats;
        }

        private static object OpNotebookChats()
        {
            AutomationElement doc = RequireGeminiDoc();
            string url = GetValue(doc) ?? "";
            Match nm = Regex.Match(url, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
            if (!nm.Success) throw new Exception("Open a notebook first (run open-notebook).");
            List<AutomationElement> rows;
            List<Dictionary<string, object>> chats = ReadNotebookChatRows(doc, out rows);
            return new Dictionary<string, object>
            {
                { "notebookId", nm.Groups[1].Value },
                { "chats", chats },
            };
        }

        private static object OpOpenNotebookChat(string title)
        {
            string wanted = (title ?? "").Trim().ToLowerInvariant();
            if (string.IsNullOrEmpty(wanted)) throw new Exception("chat title is required");
            AutomationElement doc = RequireGeminiDoc();
            string url = GetValue(doc) ?? "";
            if (!Regex.IsMatch(url, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase))
            {
                throw new Exception("Open a notebook first (run open-notebook).");
            }
            List<AutomationElement> rows;
            List<Dictionary<string, object>> chats = ReadNotebookChatRows(doc, out rows);
            int idx = -1;
            for (int i = 0; i < chats.Count; i++)
            {
                if (((string)chats[i]["title"]).ToLowerInvariant() == wanted) { idx = i; break; }
            }
            if (idx < 0)
            {
                for (int i = 0; i < chats.Count; i++)
                {
                    if (((string)chats[i]["title"]).ToLowerInvariant().Contains(wanted)) { idx = i; break; }
                }
            }
            if (idx < 0) throw new Exception("No past chat matched \"" + title + "\" in this notebook.");
            Invoke(rows[idx]);
            return new Dictionary<string, object> { { "ok", true } };
        }

        private static object OpNewNotebook(string name)
        {
            string title = (name ?? "").Trim();
            if (string.IsNullOrEmpty(title)) throw new Exception("notebook name is required");
            AutomationElement doc = RequireGeminiDoc();
            EnsureSidebarOpen(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/app/[0-9a-f]+", 5000);
            EnsureNotebooksExpanded(doc);
            WaitForSidebarLinks(doc, @"^https://gemini\.google\.com/notebooks/create$", 4000);
            AutomationElement link = FindHyperlinkByUrlRegex(doc, @"^https://gemini\.google\.com/notebooks/create$");
            if (link == null) link = FindHyperlinkByName(doc, "New notebook");
            if (link == null) throw new Exception("Could not find the New notebook link.");
            Invoke(link);

            AutomationElement input = null;
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(20000);
            while (DateTime.UtcNow < deadline)
            {
                foreach (AutomationElement ed in FindAllByControlType(doc, ControlType.Edit))
                {
                    string en = SafeName(ed);
                    if (Regex.IsMatch(en, @"Project or idea|Name of the notebook", RegexOptions.IgnoreCase))
                    {
                        input = ed;
                        break;
                    }
                }
                if (input != null) break;
                Thread.Sleep(350);
            }
            if (input == null) throw new Exception("Notebook creation form did not appear.");
            SetValue(input, title);
            Thread.Sleep(400);

            AutomationElement createBtn = FindButtonByName(doc, "Create notebook");
            if (createBtn == null) throw new Exception("Could not find the \"Create notebook\" button.");
            Invoke(createBtn);

            DateTime createdDeadline = DateTime.UtcNow.AddMilliseconds(30000);
            while (DateTime.UtcNow < createdDeadline)
            {
                Thread.Sleep(600);
                string u = GetValue(doc) ?? "";
                Match m = Regex.Match(u, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
                if (m.Success)
                {
                    return new Dictionary<string, object>
                    {
                        { "id", m.Groups[1].Value },
                        { "name", title },
                        { "url", u },
                    };
                }
            }
            throw new Exception("Notebook was not created in time.");
        }

        private static object OpRenameNotebook(string name)
        {
            string title = (name ?? "").Trim();
            if (string.IsNullOrEmpty(title)) throw new Exception("new notebook name is required");
            AutomationElement doc = RequireGeminiDoc();
            string url = GetValue(doc) ?? "";
            Match nm = Regex.Match(url, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
            if (!nm.Success) throw new Exception("Open a notebook first (run open-notebook).");

            AutomationElement settingsBtn = FindButtonByRegex(doc, @"notebook settings");
            if (settingsBtn == null) throw new Exception("Notebook settings menu was not found.");
            Invoke(settingsBtn);
            Thread.Sleep(600);

            AutomationElement renameItem = null;
            foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
            {
                if (SafeName(mi).Equals("Rename", StringComparison.OrdinalIgnoreCase)) { renameItem = mi; break; }
            }
            if (renameItem == null) throw new Exception("Could not open the rename dialog.");
            Invoke(renameItem);
            Thread.Sleep(700);

            AutomationElement input = null;
            foreach (AutomationElement ed in FindAllByControlType(doc, ControlType.Edit))
            {
                if (SafeName(ed).Equals("Rename notebook", StringComparison.OrdinalIgnoreCase)) { input = ed; break; }
            }
            if (input == null) throw new Exception("Rename dialog did not appear.");
            SetValue(input, title);
            Thread.Sleep(300);

            AutomationElement saveBtn = FindButtonByName(doc, "Save");
            if (saveBtn == null) throw new Exception("Could not save the renamed notebook.");
            Invoke(saveBtn);
            Thread.Sleep(1500);

            return new Dictionary<string, object>
            {
                { "id", nm.Groups[1].Value },
                { "name", title },
                { "url", url },
            };
        }

        private static object OpDeleteNotebook()
        {
            AutomationElement doc = RequireGeminiDoc();
            string url = GetValue(doc) ?? "";
            Match nm = Regex.Match(url, @"/notebook/([0-9a-f-]{36})", RegexOptions.IgnoreCase);
            if (!nm.Success) throw new Exception("Open a notebook first (run open-notebook).");
            string notebookId = nm.Groups[1].Value;

            AutomationElement settingsBtn = FindButtonByRegex(doc, @"notebook settings");
            if (settingsBtn == null) throw new Exception("Notebook settings menu was not found.");
            Invoke(settingsBtn);
            Thread.Sleep(600);

            AutomationElement deleteItem = null;
            foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
            {
                if (SafeName(mi).Equals("Delete", StringComparison.OrdinalIgnoreCase)) { deleteItem = mi; break; }
            }
            if (deleteItem == null) throw new Exception("Could not open the delete dialog.");
            Invoke(deleteItem);
            Thread.Sleep(700);

            AutomationElement confirmBtn = FindButtonByRegex(doc, @"^delete( everywhere)?$");
            if (confirmBtn == null) throw new Exception("Delete confirmation dialog did not appear.");
            Invoke(confirmBtn);

            DateTime deadline = DateTime.UtcNow.AddMilliseconds(35000);
            string afterUrl = url;
            while (DateTime.UtcNow < deadline)
            {
                Thread.Sleep(600);
                afterUrl = GetValue(doc) ?? "";
                if (!Regex.IsMatch(afterUrl, @"/notebook/[0-9a-f-]{36}", RegexOptions.IgnoreCase))
                {
                    return new Dictionary<string, object>
                    {
                        { "deleted", true },
                        { "id", notebookId },
                        { "url", afterUrl },
                    };
                }
            }
            throw new Exception("Notebook still open after delete.");
        }

        private static object OpAddToNotebook(string notebook)
        {
            string wanted = (notebook ?? "").Trim();
            if (string.IsNullOrEmpty(wanted)) throw new Exception("notebook name or id is required");
            AutomationElement doc = RequireGeminiDoc();
            string url = GetValue(doc) ?? "";
            Match convMatch = Regex.Match(url, @"/app/([0-9a-f]+)", RegexOptions.IgnoreCase);
            if (!convMatch.Success)
            {
                throw new Exception("Open a conversation first (run open or pass --conversation).");
            }
            string conversationId = convMatch.Groups[1].Value;

            string targetTitle = wanted;
            string resolvedId = null;
            string needle = wanted.ToLowerInvariant();
            Action scanLinks = () =>
            {
                foreach (AutomationElement link in FindAllByControlType(doc, ControlType.Hyperlink))
                {
                    string val = GetValue(link) ?? "";
                    Match nm = Regex.Match(val, @"^https://gemini\.google\.com/notebook/([0-9a-f-]{36})$", RegexOptions.IgnoreCase);
                    if (!nm.Success) continue;
                    string nbId = nm.Groups[1].Value;
                    string title = SafeName(link).Trim();
                    if (string.IsNullOrEmpty(title)) continue;
                    if (string.Equals(nbId, needle, StringComparison.OrdinalIgnoreCase) ||
                        string.Equals(title, wanted, StringComparison.OrdinalIgnoreCase))
                    {
                        targetTitle = title;
                        resolvedId = nbId;
                        return;
                    }
                    if (resolvedId == null && title.ToLowerInvariant().Contains(needle))
                    {
                        targetTitle = title;
                        resolvedId = nbId;
                    }
                }
            };
            scanLinks();
            if (resolvedId == null && Regex.IsMatch(wanted, @"^[0-9a-f-]{36}$", RegexOptions.IgnoreCase))
            {
                EnsureSidebarOpen(doc);
                EnsureNotebooksExpanded(doc);
                WaitForSidebarLinks(doc, @"/notebook/[0-9a-f-]{36}", 4000);
                scanLinks();
            }

            AutomationElement actionsBtn = null;
            DateTime btnDeadline = DateTime.UtcNow.AddMilliseconds(2500);
            while (DateTime.UtcNow < btnDeadline)
            {
                actionsBtn = FindButtonByPrefix(doc, "Open menu for conversation actions");
                if (actionsBtn != null) break;
                Thread.Sleep(200);
            }
            if (actionsBtn == null) throw new Exception("Conversation actions menu button was not found.");
            Invoke(actionsBtn);

            AutomationElement addItem = null;
            DateTime menuDeadline = DateTime.UtcNow.AddMilliseconds(2500);
            while (DateTime.UtcNow < menuDeadline)
            {
                Thread.Sleep(200);
                foreach (AutomationElement mi in FindAllByControlType(doc, ControlType.MenuItem))
                {
                    if (SafeName(mi).Trim().Equals("Add to notebook", StringComparison.OrdinalIgnoreCase))
                    {
                        addItem = mi;
                        break;
                    }
                }
                if (addItem != null) break;
            }
            if (addItem == null)
            {
                CloseOpenMenus(doc, actionsBtn);
                throw new Exception("Could not find \"Add to notebook\" in conversation menu.");
            }
            Invoke(addItem);

            AutomationElement moveDlg = null;
            DateTime dlgDeadline = DateTime.UtcNow.AddMilliseconds(4000);
            while (DateTime.UtcNow < dlgDeadline)
            {
                Thread.Sleep(200);
                foreach (AutomationElement w in FindAllByControlType(doc, ControlType.Window))
                {
                    if (SafeName(w).Trim().Equals("Move chat", StringComparison.OrdinalIgnoreCase))
                    {
                        moveDlg = w;
                        break;
                    }
                }
                if (moveDlg != null) break;
            }
            if (moveDlg == null) throw new Exception("\"Move chat\" dialog did not appear.");

            string targetLow = targetTitle.ToLowerInvariant();
            AutomationElement exactEl = null;
            string exactName = null;
            AutomationElement partialEl = null;
            string partialName = null;
            List<string> available = new List<string>();
            foreach (AutomationElement item in FindAllByControlType(moveDlg, ControlType.ListItem))
            {
                string name = SafeName(item).Trim();
                if (string.IsNullOrEmpty(name)) continue;
                available.Add(name);
                string nLow = name.ToLowerInvariant();
                if (nLow == targetLow)
                {
                    exactEl = item;
                    exactName = name;
                    break;
                }
                if (partialEl == null && (nLow.Contains(targetLow) || targetLow.Contains(nLow)))
                {
                    partialEl = item;
                    partialName = name;
                }
            }

            AutomationElement targetEl = exactEl ?? partialEl;
            string matchedName = exactName ?? partialName;
            if (targetEl == null)
            {
                AutomationElement closeBtn = FindButtonByPrefix(moveDlg, "Close");
                if (closeBtn != null) { try { Invoke(closeBtn); } catch { } }
                throw new Exception("No notebook matched \"" + wanted + "\" in Move chat dialog. Available: " + string.Join(", ", available.ToArray()));
            }
            Invoke(targetEl);

            DateTime closeDeadline = DateTime.UtcNow.AddMilliseconds(5000);
            bool closed = false;
            while (DateTime.UtcNow < closeDeadline)
            {
                Thread.Sleep(200);
                bool stillOpen = false;
                foreach (AutomationElement w in FindAllByControlType(doc, ControlType.Window))
                {
                    if (SafeName(w).Trim().Equals("Move chat", StringComparison.OrdinalIgnoreCase))
                    {
                        stillOpen = true;
                        break;
                    }
                }
                if (!stillOpen)
                {
                    closed = true;
                    break;
                }
            }
            if (!closed) throw new Exception("\"Move chat\" dialog did not close after selecting notebook.");
            Thread.Sleep(400);

            Dictionary<string, object> result = new Dictionary<string, object>
            {
                { "moved", true },
                { "notebook", matchedName },
                { "conversationId", conversationId },
                { "url", url },
            };
            if (resolvedId != null) result["notebookId"] = resolvedId;
            return result;
        }

        private static object OpStop()
        {
            AutomationElement doc = RequireGeminiDoc();
            AutomationElement stopBtn = FindButtonByRegex(doc, @"stop (response|generating)");
            if (stopBtn == null) return new Dictionary<string, object> { { "stopped", false } };
            Invoke(stopBtn);
            DateTime deadline = DateTime.UtcNow.AddMilliseconds(8000);
            while (DateTime.UtcNow < deadline)
            {
                Thread.Sleep(250);
                if (FindButtonByRegex(doc, @"stop (response|generating)") == null)
                {
                    return new Dictionary<string, object> { { "stopped", true }, { "streaming", false } };
                }
            }
            return new Dictionary<string, object> { { "stopped", false }, { "streaming", true } };
        }

        private static Bitmap CaptureWindowBitmap(AutomationElement win, out NativeMethods.RECT rect)
        {
            IntPtr hwnd = new IntPtr(win.Current.NativeWindowHandle);
            if (hwnd == IntPtr.Zero) throw new Exception("Gemini window handle unavailable.");
            if (!NativeMethods.GetWindowRect(hwnd, out rect)) throw new Exception("Could not read Gemini window bounds.");
            int w = Math.Max(1, rect.Right - rect.Left);
            int h = Math.Max(1, rect.Bottom - rect.Top);

            Bitmap bmp = new Bitmap(w, h, PixelFormat.Format32bppArgb);
            using (Graphics gfx = Graphics.FromImage(bmp))
            {
                IntPtr hdc = gfx.GetHdc();
                try
                {
                    bool ok = NativeMethods.PrintWindow(hwnd, hdc, NativeMethods.PW_RENDERFULLCONTENT);
                    if (!ok)
                    {
                        bmp.Dispose();
                        throw new Exception("PrintWindow failed for Gemini window.");
                    }
                }
                finally
                {
                    gfx.ReleaseHdc(hdc);
                }
            }
            return bmp;
        }

        private static object OpScreenshot(string filePath)
        {
            AutomationElement win = RequireGeminiWindow(true);
            NativeMethods.RECT rect;
            using (Bitmap bmp = CaptureWindowBitmap(win, out rect))
            using (MemoryStream ms = new MemoryStream())
            {
                bmp.Save(ms, ImageFormat.Png);
                byte[] bytes = ms.ToArray();
                if (!string.IsNullOrEmpty(filePath))
                {
                    string dir = Path.GetDirectoryName(filePath);
                    if (!string.IsNullOrEmpty(dir)) Directory.CreateDirectory(dir);
                    File.WriteAllBytes(filePath, bytes);
                    return new Dictionary<string, object>
                    {
                        { "path", filePath },
                        { "bytes", bytes.Length },
                        { "data", Convert.ToBase64String(bytes) },
                    };
                }
                return new Dictionary<string, object>
                {
                    { "bytes", bytes.Length },
                    { "data", Convert.ToBase64String(bytes) },
                };
            }
        }

        private static object OpExtractImages(string dir, int messageIndex)
        {
            AutomationElement win = RequireGeminiWindow(true);
            AutomationElement doc = RequireGeminiDoc();

            List<AutomationElement> responses = new List<AutomationElement>();
            foreach (AutomationElement grp in FindAllByControlType(doc, ControlType.Group))
            {
                if (SafeClass(grp).Contains("presented-response-container")) responses.Add(grp);
            }
            if (responses.Count == 0)
            {
                return new Dictionary<string, object> { { "images", new List<object>() } };
            }

            int idx = messageIndex >= 0 ? messageIndex : responses.Count - 1;
            if (idx < 0 || idx >= responses.Count)
            {
                return new Dictionary<string, object> { { "images", new List<object>() } };
            }

            AutomationElement targetResp = responses[idx];
            AutomationElement md = FindDescendantByClass(targetResp, "markdown-main-panel") ?? targetResp;
            List<AutomationElement> imgs = CollectImages(md);
            List<object> outImages = new List<object>();

            if (imgs.Count == 0)
            {
                return new Dictionary<string, object> { { "images", outImages } };
            }

            if (!string.IsNullOrEmpty(dir)) Directory.CreateDirectory(dir);
            string stamp = DateTime.UtcNow.ToString("yyyyMMdd-HHmmssfff");

            for (int i = 0; i < imgs.Count; i++)
            {
                AutomationElement img = imgs[i];
                object scrollPat;
                if (img.TryGetCurrentPattern(ScrollItemPattern.Pattern, out scrollPat))
                {
                    try
                    {
                        ((ScrollItemPattern)scrollPat).ScrollIntoView();
                        Thread.Sleep(250);
                    }
                    catch { }
                }

                System.Windows.Rect r;
                try
                {
                    r = img.Current.BoundingRectangle;
                }
                catch
                {
                    continue;
                }
                if (r.IsEmpty || r.Width < 2 || r.Height < 2) continue;

                NativeMethods.RECT winRect;
                using (Bitmap full = CaptureWindowBitmap(win, out winRect))
                {
                    int x = Math.Max(0, (int)Math.Round(r.Left - winRect.Left));
                    int y = Math.Max(0, (int)Math.Round(r.Top - winRect.Top));
                    int w = Math.Min(full.Width - x, (int)Math.Round(r.Width));
                    int h = Math.Min(full.Height - y, (int)Math.Round(r.Height));
                    if (w < 2 || h < 2) continue;

                    Rectangle cropRect = new Rectangle(x, y, w, h);
                    using (Bitmap cropped = full.Clone(cropRect, full.PixelFormat))
                    using (MemoryStream ms = new MemoryStream())
                    {
                        cropped.Save(ms, ImageFormat.Png);
                        byte[] bytes = ms.ToArray();
                        string filePath = null;
                        if (!string.IsNullOrEmpty(dir))
                        {
                            filePath = Path.Combine(dir, string.Format("gemini-image-{0}-{1}.png", stamp, i + 1));
                            File.WriteAllBytes(filePath, bytes);
                        }
                        outImages.Add(new Dictionary<string, object>
                        {
                            { "alt", SafeName(img) },
                            { "width", w },
                            { "height", h },
                            { "bytes", bytes.Length },
                            { "path", filePath },
                        });
                    }
                }
            }

            return new Dictionary<string, object> { { "images", outImages } };
        }

        // ---- Element Lookup Helpers ----

        private static string SafeName(AutomationElement el)
        {
            try { return el.Current.Name ?? ""; } catch { return ""; }
        }

        private static string SafeClass(AutomationElement el)
        {
            try { return el.Current.ClassName ?? ""; } catch { return ""; }
        }

        private static ControlType SafeControlType(AutomationElement el)
        {
            try { return el.Current.ControlType; } catch { return null; }
        }

        private static AutomationElement FindFirstByControlType(AutomationElement root, ControlType ct)
        {
            return root.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.ControlTypeProperty, ct));
        }

        private static List<AutomationElement> FindAllByControlType(AutomationElement root, ControlType ct)
        {
            List<AutomationElement> list = new List<AutomationElement>();
            AutomationElementCollection col = root.FindAll(TreeScope.Descendants, new PropertyCondition(AutomationElement.ControlTypeProperty, ct));
            foreach (AutomationElement el in col) list.Add(el);
            return list;
        }

        private static AutomationElement FindEdit(AutomationElement doc)
        {
            AutomationElement fallback = null;
            foreach (AutomationElement ed in FindAllByControlType(doc, ControlType.Edit))
            {
                if (SafeClass(ed).Contains("ql-editor")) return ed;
                if (fallback == null) fallback = ed;
            }
            return fallback;
        }

        private static AutomationElement FindButtonByName(AutomationElement root, string name)
        {
            foreach (AutomationElement b in FindAllByControlType(root, ControlType.Button))
            {
                if (SafeName(b).Equals(name, StringComparison.OrdinalIgnoreCase)) return b;
            }
            return null;
        }

        private static AutomationElement FindButtonByPrefix(AutomationElement root, string prefix)
        {
            foreach (AutomationElement b in FindAllByControlType(root, ControlType.Button))
            {
                if (SafeName(b).StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) return b;
            }
            return null;
        }

        private static AutomationElement FindButtonByRegex(AutomationElement root, string pattern)
        {
            foreach (AutomationElement b in FindAllByControlType(root, ControlType.Button))
            {
                if (Regex.IsMatch(SafeName(b), pattern, RegexOptions.IgnoreCase)) return b;
            }
            return null;
        }

        private static AutomationElement FindHyperlinkByName(AutomationElement root, string name)
        {
            foreach (AutomationElement l in FindAllByControlType(root, ControlType.Hyperlink))
            {
                if (SafeName(l).Trim().Equals(name, StringComparison.OrdinalIgnoreCase)) return l;
            }
            return null;
        }

        private static AutomationElement FindHyperlinkByUrlRegex(AutomationElement root, string pattern)
        {
            foreach (AutomationElement l in FindAllByControlType(root, ControlType.Hyperlink))
            {
                string val = GetValue(l) ?? "";
                if (Regex.IsMatch(val, pattern, RegexOptions.IgnoreCase)) return l;
            }
            return null;
        }

        // ---- JSON Arg Helpers ----

        private static string GetString(Dictionary<string, object> dict, string key)
        {
            object val;
            if (dict != null && dict.TryGetValue(key, out val) && val != null) return val.ToString();
            return null;
        }

        private static bool GetBool(Dictionary<string, object> dict, string key, bool fallback)
        {
            object val;
            if (dict != null && dict.TryGetValue(key, out val) && val is bool) return (bool)val;
            return fallback;
        }

        private static int GetInt(Dictionary<string, object> dict, string key, int fallback)
        {
            object val;
            if (dict != null && dict.TryGetValue(key, out val) && val != null)
            {
                int parsed;
                if (int.TryParse(val.ToString(), out parsed)) return parsed;
            }
            return fallback;
        }

        private static List<string> GetStringList(Dictionary<string, object> dict, string key)
        {
            List<string> list = new List<string>();
            object val;
            if (dict != null && dict.TryGetValue(key, out val) && val is ArrayList)
            {
                foreach (object item in (ArrayList)val)
                {
                    if (item != null) list.Add(item.ToString());
                }
            }
            return list;
        }
    }
}
