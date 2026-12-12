import type { ButtonHTMLAttributes, ReactNode } from "react";
import { Spinner } from "./Spinner";
import "./Button.css";

type Variant = "primary" | "ghost" | "outline" | "danger";
type Size = "sm" | "md" | "lg";

export type ButtonProps = ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: Variant;
  size?: Size;
  block?: boolean;
  icon?: ReactNode;
  children?: ReactNode;
  /** 进行中：内联活动指示器 + aria-busy，替代「点了没反应」的空白等待 */
  loading?: boolean;
};

const SPINNER_SIZE: Record<Size, number> = { sm: 12, md: 14, lg: 16 };

export function Button({
  variant = "ghost",
  size = "md",
  block = false,
  icon,
  children,
  className,
  type = "button",
  loading = false,
  ...rest
}: ButtonProps) {
  const classes = [
    "mc-btn",
    `mc-btn--${variant}`,
    `mc-btn--${size}`,
    block ? "mc-btn--block" : "",
    className ?? "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <button type={type} className={classes} aria-busy={loading || undefined} {...rest}>
      {loading ? (
        <Spinner size={SPINNER_SIZE[size]} />
      ) : icon ? (
        <span className="mc-btn__icon">{icon}</span>
      ) : null}
      {children ? <span className="mc-btn__label">{children}</span> : null}
    </button>
  );
}
