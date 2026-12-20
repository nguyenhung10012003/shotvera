import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { Copy, Download, X } from "lucide-react";
import { useT } from "../i18n";
import { copyPin, loadPin, savePinAs, type PinMeta } from "../lib/platform";

/** Always-on-top window showing a pinned screenshot. Drag to move, scroll to zoom, double-click to close. */
export function PinApp({ id }: { id: string }) {
  const [meta, setMeta] = useState<PinMeta | null>(null);
  const [zoom, setZoom] = useState(1);
  const [flash, setFlash] = useState<string | null>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const pendingBitmap = useRef<ImageBitmap | null>(null);
  const t = useT();

  useEffect(() => {
    let alive = true;
    void loadPin(id).then((loaded) => {
      if (!alive) {
        loaded.bitmap.close();
        return;
      }
      pendingBitmap.current?.close();
      pendingBitmap.current = loaded.bitmap;
      setMeta(loaded.meta);
    });
    return () => {
      alive = false;
      pendingBitmap.current?.close();
      pendingBitmap.current = null;
    };
  }, [id]);

  useLayoutEffect(() => {
    const c = canvas.current;
    const bmp = pendingBitmap.current;
    if (!c || !meta || !bmp) return;
    c.width = meta.width;
    c.height = meta.height;
    c.getContext("2d")!.drawImage(bmp, 0, 0);
    // The pixels live on the canvas now; release the ImageBitmap immediately.
    bmp.close();
    pendingBitmap.current = null;
  }, [meta]);

  useEffect(() => {
    if (!meta) return;
    void getCurrentWindow().setSize(new LogicalSize(Math.round(meta.cssWidth * zoom), Math.round(meta.cssHeight * zoom)));
  }, [zoom, meta]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") void getCurrentWindow().close();
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "c") void doCopy();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const notify = (text: string) => {
    setFlash(text);
    window.setTimeout(() => setFlash(null), 1200);
  };
  const doCopy = async () => {
    if (!meta) return;
    await copyPin(id);
    notify(t("common.copied"));
  };
  const doSave = async () => {
    if (!meta) return;
    const win = getCurrentWindow();
    await win.setAlwaysOnTop(false);
    try {
      const path = await savePinAs(id);
      if (path) notify(t("common.saved"));
    } finally {
      await win.setAlwaysOnTop(true);
    }
  };

  if (!meta) return null;

  return (
    <div
      className="pin-root"
      onMouseDown={(e) => {
        if (e.button === 0 && !(e.target as HTMLElement).closest("button")) void getCurrentWindow().startDragging();
      }}
      onDoubleClick={() => void getCurrentWindow().close()}
      onWheel={(e) => setZoom((z) => Math.min(5, Math.max(0.2, z * (e.deltaY > 0 ? 0.92 : 1.08))))}
    >
      <canvas ref={canvas} className="pin-canvas" />
      <div className="pin-bar">
        <button onClick={() => void doCopy()} data-tip={t("common.copy")}>
          <Copy size={14} />
        </button>
        <button onClick={() => void doSave()} data-tip={t("common.save")}>
          <Download size={14} />
        </button>
        <button onClick={() => setZoom(1)} className="pin-zoom">
          {Math.round(zoom * 100)}%
        </button>
        <button onClick={() => void getCurrentWindow().close()} data-tip={t("toolbar.close")}>
          <X size={14} />
        </button>
      </div>
      {flash && <div className="pin-flash">{flash}</div>}
    </div>
  );
}
