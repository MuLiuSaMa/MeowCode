import { describe, expect, it } from "vitest";
import { parseReleaseNotes } from "./components/ReleaseNotes";

describe("发行日志解析", () => {
  it("把 ### 标题拆成分区，- 与数字列表去掉符号", () => {
    const parsed = parseReleaseNotes(
      [
        "开头一句说明",
        "",
        "### 新增功能",
        "",
        "- 新增系统通知回复对话",
        "- 新增子Agent可后台运行",
        "",
        "### 问题修复",
        "",
        "1. 修复模型更新机制异常",
        "2. 修复折叠对话后无法保存",
      ].join("\n"),
    );
    expect(parsed.intro).toEqual(["开头一句说明"]);
    expect(parsed.sections).toHaveLength(2);
    expect(parsed.sections[0]).toMatchObject({
      kind: "feature",
      title: "新增功能",
      items: ["新增系统通知回复对话", "新增子Agent可后台运行"],
    });
    expect(parsed.sections[1].items).toEqual(["修复模型更新机制异常", "修复折叠对话后无法保存"]);
  });

  it("五类标题映射到对应图标/颜色分区", () => {
    const parsed = parseReleaseNotes(
      ["### 新增功能", "### 问题修复", "### 重要更新", "### 体验优化", "### 其他变更"].join("\n"),
    );
    expect(parsed.sections.map((section) => section.kind)).toEqual([
      "feature",
      "fix",
      "important",
      "improve",
      "other",
    ]);
  });

  it("未知标题保留原文并归入 other", () => {
    const parsed = parseReleaseNotes("### 杂项\n- 一条内容");
    expect(parsed.sections[0]).toMatchObject({
      kind: "other",
      title: "杂项",
      items: ["一条内容"],
    });
  });

  it("没有标题的纯文本按开场段落处理", () => {
    const parsed = parseReleaseNotes("第一段\n第二段");
    expect(parsed.sections).toEqual([]);
    expect(parsed.intro).toEqual(["第一段", "第二段"]);
  });
});
