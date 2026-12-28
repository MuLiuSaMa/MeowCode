// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { decorateFileLinks, revealPathForLink } from "./markdown-file-links";

function render(html: string, interactive = true): Document {
  const doc = new DOMParser().parseFromString(html, "text/html");
  decorateFileLinks(doc, interactive);
  return doc;
}

describe("decorateFileLinks", () => {
  it("行内代码里的文件路径 → 可点击的文件元素", () => {
    const doc = render('<p>改了 <code>desktop/src/island/IslandApp.tsx</code> 这个文件</p>');
    const chip = doc.querySelector(".mc-mdfile");
    expect(chip).not.toBeNull();
    expect(chip?.tagName).toBe("BUTTON");
    expect(chip?.getAttribute("data-open-file")).toBe("desktop/src/island/IslandApp.tsx");
    expect(chip?.getAttribute("type")).toBe("button");
    expect(chip?.getAttribute("title")).toBe("desktop/src/island/IslandApp.tsx");
    // 只显示文件名，不显示整条路径
    expect(chip?.querySelector(".mc-mdfile__name")?.textContent).toBe("IslandApp.tsx");
    expect(chip?.textContent).toBe("IslandApp.tsx");
    // 图标按语法类型注入品牌色
    const icon = chip?.querySelector("svg.mc-fileicon");
    expect(icon).not.toBeNull();
    expect(icon?.getAttribute("style")).toContain("--file-tint");
  });

  it("命令 / 函数名 / 版本号保持代码样式", () => {
    const doc = render(
      "<p><code>pnpm typecheck</code> <code>run_powercfg</code> <code>v1.2.3</code></p>",
    );
    expect(doc.querySelectorAll(".mc-mdfile")).toHaveLength(0);
    expect(doc.querySelectorAll("code")).toHaveLength(3);
  });

  it("代码块里的路径不动", () => {
    const doc = render("<pre><code>src/App.tsx\nfoo.ts</code></pre>");
    expect(doc.querySelectorAll(".mc-mdfile")).toHaveLength(0);
    expect(doc.querySelector("pre > code")?.textContent).toBe("src/App.tsx\nfoo.ts");
  });

  it("没有右侧面板时渲染成静态元素而不是按钮", () => {
    const doc = render("<p><code>island.css</code></p>", false);
    const chip = doc.querySelector(".mc-mdfile");
    expect(chip?.tagName).toBe("SPAN");
    expect(chip?.hasAttribute("data-open-file")).toBe(false);
    expect(chip?.textContent).toBe("island.css");
  });

  it("同一段正文里文件和普通代码混合时各归各的", () => {
    const doc = render(
      "<ul><li><code>src-tauri/src/optimization.rs</code></li><li><code>cargo check</code></li><li><code>README.md</code></li></ul>",
    );
    const chips = Array.from(doc.querySelectorAll(".mc-mdfile"));
    expect(chips).toHaveLength(2);
    expect(chips.map((chip) => chip.getAttribute("data-open-file"))).toEqual([
      "src-tauri/src/optimization.rs",
      "README.md",
    ]);
    expect(doc.querySelectorAll("code")).toHaveLength(1);
    expect(doc.querySelector("code")?.textContent).toBe("cargo check");
  });
});

describe("revealPathForLink", () => {
  const workspace = "D:\\demo";

  function link(href: string): Element {
    const anchor = render("<a>报告.xlsx</a>").querySelector("a")!;
    anchor.setAttribute("href", href);
    return anchor;
  }

  it("从 Excel 描述链接的子节点读取原始 href，解码中文和空格", () => {
    const doc = render(
      '<a href="/D:/demo/reports/%E6%9C%88%E6%8A%A5%202026.xlsx"><strong>查看 Excel 汇总表</strong></a>',
    );
    expect(revealPathForLink(doc.querySelector("strong")!, workspace)).toBe(
      "D:\\demo\\reports\\月报 2026.xlsx",
    );
  });

  it("链接内的普通行内代码只是描述文字", () => {
    const doc = render('<a href="reports/summary.xlsx"><code>下载 Excel</code></a>');
    expect(revealPathForLink(doc.querySelector("code")!, workspace)).toBe(
      "D:\\demo\\reports\\summary.xlsx",
    );
  });

  it("链接里即便有文件按钮也以 href 为准，外链或空链接不回退", () => {
    const doc = render('<a href="note.md"><code>src/index.ts</code></a>');
    const name = doc.querySelector(".mc-mdfile__name")!;
    expect(revealPathForLink(name, workspace)).toBe("D:\\demo\\note.md");
    for (const href of ["https://example.com/report.xlsx", "", "#L12"]) {
      doc.querySelector("a")!.setAttribute("href", href);
      expect(revealPathForLink(name, workspace)).toBeNull();
    }
  });

  it("单独的按钮及其图标、文件名都使用 data-open-file 中的完整路径", () => {
    const doc = render("<code>src/index.ts</code>");
    for (const selector of ["button", "svg", ".mc-mdfile__name"]) {
      expect(revealPathForLink(doc.querySelector(selector)!, workspace)).toBe("D:\\demo\\src\\index.ts");
    }
  });

  it.each([
    ["D:/demo/note.md:1", "D:\\demo\\note.md"],
    ["d:\\DEMO\\src\\index.ts:12:3", "D:\\demo\\src\\index.ts"],
    ["./reports/季度 报告.xlsx", "D:\\demo\\reports\\季度 报告.xlsx"],
    ["src\\index.ts#L42", "D:\\demo\\src\\index.ts"],
    ["docs/../README.md", "D:\\demo\\README.md"],
    ["Dockerfile", "D:\\demo\\Dockerfile"],
  ])("规范化 Windows 文件路径 %s", (href, expected) => {
    expect(revealPathForLink(link(href), "D:/demo/")).toBe(expected);
  });

  it("POSIX 绝对和相对路径保留正斜杠，按大小写区分工作区", () => {
    expect(revealPathForLink(link("/work/demo/note.md#L1"), "/work/demo")).toBe("/work/demo/note.md");
    expect(revealPathForLink(link("./src/index.ts"), "/work/demo/")).toBe("/work/demo/src/index.ts");
    expect(revealPathForLink(link("/work/Demo/note.md"), "/work/demo")).toBeNull();
  });

  it.each([
    "https://example.com/report.xlsx", "mailto:demo@example.com", "file:///D:/demo/note.md",
    "custom:note.md", "https%3A%2F%2Fexample.com%2Fnote.md", "//server/share/note.md",
    "\\\\server\\share\\note.md", "%5C%5Cserver%5Cnote.md", "E:/demo/note.md", "D:note.md",
    "/other/note.md", "D:/demo-old/note.md", "../note.md", "D:/demo/../note.md",
    "..%5Cnote.md", "%2e%2e%2fnote.md", "%252e%252e%252fnote.md", "src/../../note.md",
    "", "   ", "#note.md", "#L1", "./", "reports/", "reports", "note.md?download=1",
    "note%00.md", "%E6%zz.xlsx", "note.md:abc", "note*.md", "NUL.xlsx", "docs.md/..",
  ])("拒绝外链、越界或无效路径 %s", (href) => {
    expect(revealPathForLink(link(href), workspace)).toBeNull();
  });

  it("不从普通文本、静态元素、无关按钮或代码块中取路径", () => {
    const doc = render(
      '<p>note.md</p><code>note.md</code><button data-open-file="note.md">查看</button>' +
      '<pre><code><a href="note.md">note.md</a></code></pre>',
      false,
    );
    for (const selector of ["p", ".mc-mdfile", "button", "pre a"]) {
      expect(revealPathForLink(doc.querySelector(selector)!, workspace)).toBeNull();
    }
  });

  it("没有有效的本地绝对工作区时不提供定位", () => {
    for (const root of [undefined, null, "", "   ", "demo", "//server/share"]) {
      expect(revealPathForLink(link("D:/demo/note.md"), root)).toBeNull();
    }
  });
});