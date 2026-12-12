import { useEffect, useRef, type RefObject } from "react";

/**
 * 非模态浮层的公共行为：外部点击关闭、Esc 关闭、焦点移入、关闭后焦点归还。
 *
 * 模态弹窗走 ui/Dialog 的原生 <dialog>——焦点陷阱、Esc、背景 inert 全免费。
 * 锚定在触发器旁边的浮层（上下文用量、模型选择、分支切换、日期选择）不是模态，
 * 不该锁住焦点，但焦点仍要进得去、关闭后还得回来，否则键盘用户开了浮层却还在
 * 原处按上下键，Esc 也可能关不掉。
 *
 * 定位故意不收进这里：ContextPopover 是纯 CSS 锚定（JS 量一次 rect 后窗口缩放
 * 会漂），DatePicker / ModelPopover 是 JS fixed 定位，强行统一会倒退。
 *
 * 浮层根节点需要 tabIndex={-1} 才能成为合法的焦点目标；它是容器不是控件，
 * 所以样式里要把它自身的 focus 轮廓去掉。
 */
export function usePopover(
  ref: RefObject<HTMLElement | null>,
  open: boolean,
  onClose: () => void,
  options?: {
    /** 点到这些元素里不算「点到外面」（触发器自己负责开关） */
    ignoreRefs?: Array<RefObject<HTMLElement | null>>;
    /** 同上，按选择器豁免（触发器不在本组件里、拿不到 ref 时用） */
    ignoreSelectors?: string[];
  },
) {
  const returnTo = useRef<HTMLElement | null>(null);
  // onClose / options 常是内联对象，放进依赖会让 effect 每轮重跑并反复抢焦点
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const ignoreRefs = options?.ignoreRefs;
  const ignoreSelectors = options?.ignoreSelectors;
  const ignoreRefsRef = useRef(ignoreRefs);
  ignoreRefsRef.current = ignoreRefs;
  const ignoreSelectorsRef = useRef(ignoreSelectors);
  ignoreSelectorsRef.current = ignoreSelectors;

  useEffect(() => {
    if (!open) return;
    const active = document.activeElement;
    returnTo.current = active instanceof HTMLElement ? active : null;

    const el = ref.current;
    // 浮层里已有 autoFocus 的输入框就别抢它
    if (el && !el.contains(active)) el.focus({ preventScroll: true });

    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node;
      if (ref.current?.contains(target)) return;
      for (const ignore of ignoreRefsRef.current ?? []) {
        if (ignore.current?.contains(target)) return;
      }
      const asElement = target instanceof Element ? target : null;
      for (const selector of ignoreSelectorsRef.current ?? []) {
        if (asElement?.closest?.(selector)) return;
      }
      onCloseRef.current();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onCloseRef.current();
    };

    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKeyDown);
      returnTo.current?.focus({ preventScroll: true });
      returnTo.current = null;
    };
  }, [open, ref]);
}
