import asking from "../agent-asking.wav";
import askingInline from "../agent-asking.wav?inline";
import finished from "../agent-finished.wav";
import finishedInline from "../agent-finished.wav?inline";

const SOUNDS = { asking: [asking, askingInline], finished: [finished, finishedInline] };

/** Plays a notification sound. WebKitGTK cannot load media from `tauri://`, so a failure retries the inlined copy. */
export function playSound(kind: keyof typeof SOUNDS) {
  if (typeof Audio === "undefined") return;
  const [url, inline] = SOUNDS[kind];
  void new Audio(url).play()?.catch(() => new Audio(inline).play()).catch(() => {});
}
