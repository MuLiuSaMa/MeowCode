import { useState } from "react";
import type { TimelineImage } from "../../api";
import { Dialog } from "./Dialog";
import "./ShotGallery.css";

/**
 * 图片画廊：工具返回的截图 / 回合末尾的结果图共用。
 * 每张图点开进遮罩层看大图，点任意处或 Esc 关闭。
 *
 * 放大层走原生 <dialog>：此前是自绘 role="dialog" aria-modal="true"，声明了模态
 * 却没有焦点陷阱，键盘用户能 Tab 到背后的对话里。
 */
export function ShotGallery({
  images,
  label,
  className,
}: {
  images: TimelineImage[];
  /** 无障碍名称与 hover 提示（截图 / 网页截图） */
  label: string;
  /** 额外的定位类（工具行缩进、回合末对齐各不相同） */
  className?: string;
}) {
  const [zoom, setZoom] = useState<TimelineImage | null>(null);
  const shots = images.filter((image) => image.dataUrl || image.src);
  if (!shots.length) return null;
  const srcOf = (image: TimelineImage) => image.dataUrl ?? image.src ?? "";
  return (
    <>
      <div className={className ? `mc-shots ${className}` : "mc-shots"}>
        {shots.map((image, index) => (
          <button
            key={`${image.mimeType}-${index}`}
            type="button"
            className="mc-shot"
            title={label}
            aria-label={label}
            onClick={() => setZoom(image)}
          >
            <img src={srcOf(image)} alt={label} loading="lazy" />
          </button>
        ))}
      </div>
      <Dialog
        open={zoom !== null}
        onClose={() => setZoom(null)}
        ariaLabel={label}
        className="mc-dialog--shotzoom"
      >
        {zoom ? (
          <div className="mc-shotzoom" onClick={() => setZoom(null)}>
            <img src={srcOf(zoom)} alt={label} />
          </div>
        ) : null}
      </Dialog>
    </>
  );
}