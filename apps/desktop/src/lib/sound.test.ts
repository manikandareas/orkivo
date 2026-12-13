import { afterEach, expect, it, vi } from "vitest";
import { playSound } from "./sound";

afterEach(() => vi.unstubAllGlobals());

/** Records every source played; sources for which `fails` is true reject like WebKitGTK does. */
function stubAudio(fails: (src: string) => boolean) {
  const played: string[] = [];
  vi.stubGlobal("Audio", class {
    constructor(private src: string) {}
    play() {
      played.push(this.src);
      return fails(this.src) ? Promise.reject(new Error("NotSupportedError")) : Promise.resolve();
    }
  });
  return played;
}

it("retries with the inlined sound only when the file cannot be played", async () => {
  const linux = stubAudio((src) => !src.startsWith("data:"));
  playSound("finished");
  await vi.waitFor(() => expect(linux).toHaveLength(2));
  expect(linux[1]).toMatch(/^data:audio\/wav;base64,/);

  const others = stubAudio(() => false);
  playSound("asking");
  await new Promise((done) => setTimeout(done));
  expect(others).toEqual([expect.stringContaining("agent-asking.wav")]);
});
