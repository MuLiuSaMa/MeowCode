import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { LuCheck, LuChevronDown, LuX } from "react-icons/lu";
import "./CustomSelect.css";

export type CustomSelectOption<T extends string> = {
  value: T;
  label: string;
  description?: string;
  disabled?: boolean;
  /** 行内删除（如外观页的已导入字体）：选项右侧出现 ×，点了只删不选 */
  onDelete?: () => void;
};

/**
 * 自绘下拉选择器（不使用原生 <select>）。
 * 按钮 + listbox 浮层，支持键盘上下选择、Enter 确认、Esc 关闭。
 * 菜单通过 portal 挂到 body（fixed 定位）：设置卡片 overflow:hidden 不会把它裁掉。
 */
export function CustomSelect<T extends string>({
  value,
  options,
  onChange,
  ariaLabel,
  placement = "bottom",
  className,
  disabled = false,
  icon,
}: {
  value: T;
  options: Array<CustomSelectOption<T>>;
  onChange: (value: T) => void;
  ariaLabel?: string;
  /** 期望的展开方向；视口空间不够时会自动向上翻 */
  placement?: "bottom" | "top";
  className?: string;
  disabled?: boolean;
  /** 选中值左侧的图标（沙箱模式等带语义的选择器） */
  icon?: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(0);
  const [menuStyle, setMenuStyle] = useState<CSSProperties | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const menuId = useId();
  const { t } = useTranslation("common");
  const selectedIndex = Math.max(
    0,
    options.findIndex((option) => option.value === value),
  );
  const selected = options[selectedIndex];

  useEffect(() => {
    if (!open) return;
    const closeOnOutside = (event: PointerEvent) => {
      const target = event.target as Node;
      if (rootRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      setOpen(false);
    };
    document.addEventListener("pointerdown", closeOnOutside);
    return () => document.removeEventListener("pointerdown", closeOnOutside);
  }, [open]);

  /** 按按钮当前位置算出菜单坐标：优先向下，空间不够向上翻，maxHeight 压到可用空间 */
  const placeMenu = useCallback(() => {
    const rect = buttonRef.current?.getBoundingClientRect();
    if (!rect) return;
    const below = window.innerHeight - rect.bottom;
    const upward = placement === "top" || (placement === "bottom" && below < 160 && rect.top > below);
    setMenuStyle(
      upward
        ? {
            position: "fixed",
            left: rect.left,
            bottom: window.innerHeight - rect.top + 6,
            minWidth: rect.width,
            maxWidth: Math.max(rect.width, window.innerWidth - rect.left - 12),
            maxHeight: Math.max(120, rect.top - 18),
          }
        : {
            position: "fixed",
            left: rect.left,
            top: rect.bottom + 6,
            minWidth: rect.width,
            maxWidth: Math.max(rect.width, window.innerWidth - rect.left - 12),
            maxHeight: Math.max(120, below - 18),
          },
    );
  }, [placement]);

  // 滚动 / 窗口缩放时菜单要跟着按钮走
  useEffect(() => {
    if (!open) return;
    placeMenu();
    window.addEventListener("resize", placeMenu);
    window.addEventListener("scroll", placeMenu, true);
    return () => {
      window.removeEventListener("resize", placeMenu);
      window.removeEventListener("scroll", placeMenu, true);
    };
  }, [open, placeMenu]);

  // 键盘上下移动时让激活项滚进可视区（长列表，比如系统字体）
  useEffect(() => {
    if (!open) return;
    menuRef.current?.querySelector('[data-active="true"]')?.scrollIntoView({ block: "nearest" });
  }, [activeIndex, open]);

  const openMenu = () => {
    if (disabled) return;
    setActiveIndex(selectedIndex);
    placeMenu();
    setOpen(true);
  };

  const selectAt = (index: number) => {
    const option = options[index];
    if (!option || option.disabled) return;
    onChange(option.value);
    setOpen(false);
    buttonRef.current?.focus();
  };

  /** 方向键跳过禁用项；整表全禁用时原地不动 */
  const step = (from: number, dir: 1 | -1) => {
    const n = options.length;
    for (let i = 1; i <= n; i++) {
      const index = (from + dir * i + n * 2) % n;
      if (!options[index]?.disabled) return index;
    }
    return from;
  };
  /** Home / End：跳到第一个 / 最后一个未禁用的选项 */
  const edge = (dir: 1 | -1) => {
    const n = options.length;
    for (let i = 0; i < n; i++) {
      const index = dir === 1 ? i : n - 1 - i;
      if (!options[index]?.disabled) return index;
    }
    return 0;
  };

  const optionId = (index: number) => `${menuId}-opt-${index}`;

  const handleKeyDown = (event: KeyboardEvent) => {
    if (disabled) return;
    if (event.key === "Escape") {
      setOpen(false);
      return;
    }
    if (!open) {
      if (["ArrowDown", "ArrowUp", "Enter", " "].includes(event.key)) {
        event.preventDefault();
        openMenu();
      }
      return;
    }
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setActiveIndex((index) => step(index, 1));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setActiveIndex((index) => step(index, -1));
    } else if (event.key === "Home") {
      event.preventDefault();
      setActiveIndex(edge(1));
    } else if (event.key === "End") {
      event.preventDefault();
      setActiveIndex(edge(-1));
    } else if (event.key === "Delete" || event.key === "Backspace") {
      // 行内删除此前只有指针能触发（选项本身是 button，删除控件不能嵌套成 button，
      // 而 Tab 又会关菜单）。给激活项补一个快捷键，让它键盘可达。
      const option = options[activeIndex];
      if (option?.onDelete) {
        event.preventDefault();
        option.onDelete();
      }
    } else if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      selectAt(activeIndex);
    } else if (event.key === "Tab") {
      setOpen(false);
    }
  };

  return (
    <div
      ref={rootRef}
      className={["mc-customselect", className ?? ""].filter(Boolean).join(" ")}
      data-open={open}
      data-disabled={disabled}
    >
      <button
        ref={buttonRef}
        type="button"
        className="mc-customselect__button"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? menuId : undefined}
        // 菜单经 portal 挂在 body（或所在 dialog）下，不在按钮的 DOM 子树里，
        // 所以要用 aria-owns 声明归属，aria-activedescendant 指向当前激活项才有效。
        aria-owns={open ? menuId : undefined}
        aria-activedescendant={open ? optionId(activeIndex) : undefined}
        aria-label={ariaLabel}
        disabled={disabled}
        onClick={() => (open ? setOpen(false) : openMenu())}
        onKeyDown={handleKeyDown}
      >
        <span className="mc-customselect__label">
          {icon ? (
            <span className="mc-customselect__icon" aria-hidden>
              {icon}
            </span>
          ) : null}
          <span className="mc-customselect__value">{selected?.label ?? ""}</span>
        </span>
        <LuChevronDown size={13} className="mc-customselect__chevron" aria-hidden />
      </button>

      {open
        ? createPortal(
            <div
              ref={menuRef}
              id={menuId}
              role="listbox"
              style={menuStyle ?? undefined}
              className="mc-customselect__menu"
              onKeyDown={handleKeyDown}
            >
              {options.map((option, index) => (
                <button
                  key={option.value}
                  type="button"
                  role="option"
                  id={optionId(index)}
                  aria-selected={option.value === value}
                  aria-keyshortcuts={option.onDelete ? "Delete" : undefined}
                  // 焦点始终留在触发按钮上，激活项由 aria-activedescendant 播报；
                  // 选项不进 Tab 序（Tab 是「关菜单」）。
                  tabIndex={-1}
                  className="mc-customselect__option"
                  data-active={index === activeIndex}
                  data-disabled={option.disabled}
                  disabled={option.disabled}
                  onMouseEnter={() => setActiveIndex(index)}
                  onClick={() => selectAt(index)}
                >
                  <span className="mc-customselect__optiontext">
                    <span className="mc-customselect__optionlabel">{option.label}</span>
                    {option.description ? (
                      <span className="mc-customselect__optiondesc">{option.description}</span>
                    ) : null}
                  </span>
                  {option.onDelete || option.value === value ? (
                    <span className="mc-customselect__optionactions">
                      {option.onDelete ? (
                        // 纯指针可达的视觉控件：键盘走上面 Delete 快捷键
                        // （选项本身是 button，不能再嵌套 button，Tab 又是「关菜单」）。
                        <span
                          aria-hidden
                          className="mc-customselect__optiondelete"
                          title={t("delete")}
                          onClick={(event) => {
                            // 只删不选：别让点击冒泡成「选中这一项」
                            event.stopPropagation();
                            event.preventDefault();
                            option.onDelete?.();
                          }}
                        >
                          <LuX size={12} />
                        </span>
                      ) : null}
                      {option.value === value ? <LuCheck size={14} aria-hidden /> : null}
                    </span>
                  ) : null}
                </button>
              ))}
            </div>,
            // 原生 <dialog> 打开时处于 top layer，portal 到 body 的菜单会被整个压在弹窗底下：
            // 检测到组件位于 dialog 内时改挂到该 dialog 元素上，让菜单跟随进入 top layer。
            (rootRef.current?.closest("dialog") as HTMLElement | null) ?? document.body,
          )
        : null}
    </div>
  );
}
