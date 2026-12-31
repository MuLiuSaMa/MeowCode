import { inlineFileLabel, inlineFilePathOf } from "./file-links";
import { fileIconMarkup } from "./components/ui/FileIcon";

/**
 * 把正文里的行内代码文件路径替换成「文件元素」（类型图标 + 文件名）。
 *
 * 单独成模块的原因：这是纯 DOM 变换，不依赖 React 渲染管线，
 * 可以直接用 jsdom 单测，不用把整个聊天 Markdown 组件拉起来。
 */

/**
 * @param doc 已由 marked + DOMPurify 渲染好的文档
 * @param interactive 有右侧面板的宿主才渲染成按钮（否则是静态元素）
 * @returns 是否有代码块被替换
 */
export function decorateFileLinks(doc: Document, interactive: boolean): boolean {
  let touched = false;
  for (const code of Array.from(doc.querySelectorAll("code"))) {
    // 代码块里的内容不是「文中提到的文件」：整段源码保持原样
    if (code.closest("pre")) continue;
    const path = inlineFilePathOf(code.textContent ?? "");
    if (!path) continue;
    const chip = doc.createElement(interactive ? "button" : "span");
    chip.className = "mc-mdfile";
    chip.title = path;
    if (interactive) {
      chip.setAttribute("type", "button");
      chip.setAttribute("data-open-file", path);
    }
    chip.innerHTML = `${fileIconMarkup(path, 12)}<span class="mc-mdfile__name"></span>`;
    const name = chip.querySelector(".mc-mdfile__name");
    if (name) name.textContent = inlineFileLabel(path);
    code.replaceWith(chip);
    touched = true;
  }
  return touched;
}

/** 右键定位只看链接目标，不把描述文字或外链里的文件按钮当成本地路径。 */
export function revealPathForLink(
  target: Element,
  workspace: string | null | undefined,
): string | null {
  if (!workspace || target.closest("pre")) return null;
  const raw =
    target.closest("a[href]")?.getAttribute("href") ??
    target.closest("button.mc-mdfile[data-open-file]")?.getAttribute("data-open-file");
  if (!raw) return null;

  // 先解码再检查边界，避免漏掉编码的分隔符和 ..。
  let path: string;
  try {
    path = decodeURIComponent(raw.trim()).replace(/\\/g, "/");
  } catch {
    return null;
  }
  path = path.replace(/^\/(?=[a-z]:\/)/i, "").replace(/(?::\d+(?::\d+)?|#L\d+)$/i, "");
  if (path.startsWith("//") || path.startsWith("~/")) return null;

  const root = workspace.replace(/\\/g, "/");
  const windows = /^[a-z]:\//i.test(root);
  if (!windows && !/^\/(?!\/)/.test(root)) return null;
  const prefix = root.replace(/\/+$/, "") + "/";
  // 绝对路径必须匹配整个工作区目录，不能仅匹配到同名前缀。
  if (/^(?:[a-z]:)?\//i.test(path)) {
    const head = path.slice(0, prefix.length);
    if (windows ? head.toLowerCase() !== prefix.toLowerCase() : head !== prefix) return null;
    path = path.slice(prefix.length);
  }

  // 去掉盘符和行列号后仍有冒号的（含 URL scheme）不是本地文件链接。
  if (/[<>:"|?*#\p{Cc}]|%[\da-f]{2}/iu.test(path) || /[/.]$/.test(path)) return null;
  const parts: string[] = [];
  for (const part of path.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (!parts.pop()) return null;
      continue;
    }
    if (/[. ]$/.test(part)) return null;
    if (windows && /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part)) return null;
    parts.push(part);
  }
  // 无扩展名时沿用文件按钮的约定文件名（如 Dockerfile），不把普通目录当文件。
  const name = parts.at(-1);
  if (!name || (!name.includes(".") && !inlineFilePathOf(name))) return null;
  const absolute = prefix + parts.join("/");
  return windows ? absolute.replace(/\//g, "\\") : absolute;
}