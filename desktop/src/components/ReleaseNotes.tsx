import { useMemo, type ReactNode } from "react";
import type { IconType } from "react-icons";
import { LuGauge, LuList, LuSparkles, LuStar, LuWrench } from "react-icons/lu";
import "./ReleaseNotes.css";

/** 更新日志分区：只有这几类标题，各配一个图标与提示色 */
export type ReleaseSectionKind = "feature" | "fix" | "important" | "improve" | "other";

export type ReleaseSection = {
  kind: ReleaseSectionKind;
  title: string;
  items: string[];
};

export type ParsedReleaseNotes = {
  intro: string[];
  sections: ReleaseSection[];
};

const SECTION_META: Record<ReleaseSectionKind, { icon: IconType }> = {
  feature: { icon: LuSparkles },
  fix: { icon: LuWrench },
  important: { icon: LuStar },
  improve: { icon: LuGauge },
  other: { icon: LuList },
};

function sectionKind(title: string): ReleaseSectionKind {
  if (/新增|新功能/.test(title)) return "feature";
  if (/修复/.test(title)) return "fix";
  if (/重要/.test(title)) return "important";
  if (/优化|改进/.test(title)) return "improve";
  return "other";
}

/**
 * 把 GitCode release body（GitHub 风格 markdown）拆成分区。
 * 只处理实际会用到的语法：`### 标题`、`- / * / 数字.` 列表、其余按段落。
 */
export function parseReleaseNotes(notes: string): ParsedReleaseNotes {
  const intro: string[] = [];
  const sections: ReleaseSection[] = [];
  let current: ReleaseSection | null = null;
  for (const raw of notes.replace(/\r\n?/g, "\n").split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    const heading = /^#{1,6}\s+(.+)$/.exec(line);
    if (heading) {
      const title = heading[1].trim();
      current = { kind: sectionKind(title), title, items: [] };
      sections.push(current);
      continue;
    }
    const bullet = /^(?:[-*+]|\d+[.)])\s+(.+)$/.exec(line);
    const text = (bullet ? bullet[1] : line).trim();
    if (!text) continue;
    if (current) current.items.push(text);
    else intro.push(text);
  }
  return { intro, sections };
}

/** 行内只认 **加粗** 与 `代码`，其余按纯文本渲染（不注入 HTML） */
function renderInline(text: string, keyPrefix: string): ReactNode[] {
  return text
    .split(/(\*\*[^*]+\*\*|`[^`]+`)/g)
    .filter(Boolean)
    .map((part, index) => {
      const key = `${keyPrefix}-${index}`;
      if (part.startsWith("**") && part.endsWith("**")) {
        return <strong key={key}>{part.slice(2, -2)}</strong>;
      }
      if (part.startsWith("`") && part.endsWith("`")) {
        return (
          <code className="mc-release-notes__code" key={key}>
            {part.slice(1, -1)}
          </code>
        );
      }
      return <span key={key}>{part}</span>;
    });
}

/**
 * 发行日志分区渲染：标题前面加图标、四类用各自的低饱和提示色，列表去 markdown 符号。
 * 悬停卡与更新弹窗共用，避免一处是原文、一处是渲染结果。
 */
export function ReleaseNotes({ notes, empty }: { notes: string; empty: string }) {
  const parsed = useMemo(() => parseReleaseNotes(notes), [notes]);
  if (!parsed.intro.length && !parsed.sections.length) {
    return <span className="mc-release-notes__empty">{empty}</span>;
  }
  return (
    <div className="mc-release-notes">
      {parsed.intro.length ? (
        <div className="mc-release-notes__intro">
          {parsed.intro.map((line, index) => (
            <p key={`intro-${index}`}>{renderInline(line, `intro-${index}`)}</p>
          ))}
        </div>
      ) : null}
      {parsed.sections.map((section, index) => {
        const Icon = SECTION_META[section.kind].icon;
        return (
          <section
            className="mc-release-notes__section"
            data-kind={section.kind}
            key={`${section.title}-${index}`}
          >
            <h4 className="mc-release-notes__title">
              <Icon size={12} aria-hidden="true" />
              {section.title}
            </h4>
            {section.items.length ? (
              <ul className="mc-release-notes__list">
                {section.items.map((item, itemIndex) => (
                  <li key={`item-${itemIndex}`}>{renderInline(item, `item-${index}-${itemIndex}`)}</li>
                ))}
              </ul>
            ) : null}
          </section>
        );
      })}
    </div>
  );
}
