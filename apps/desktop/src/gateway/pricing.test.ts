import { describe, expect, it } from "vitest";
import { FALLBACK_IMAGE_PRICE, FALLBACK_PRICE, formatPrice, resolveModelPrice, stripChannelPrefix } from "./pricing";

describe("pricing resolver", () => {
  it("strips channel prefix correctly", () => {
    expect(stripChannelPrefix("cursor/claude-sonnet-5")).toBe("claude-sonnet-5");
    expect(stripChannelPrefix("chatgpt/gpt-5-codex")).toBe("gpt-5-codex");
    expect(stripChannelPrefix("test01/claude-3.7-sonnet")).toBe("claude-3.7-sonnet");
    expect(stripChannelPrefix("gpt-4o")).toBe("gpt-4o");
  });

  it("resolves curated models with accurate prices including Cache Write", () => {
    const sonnet = resolveModelPrice("claude-sonnet-5");
    expect(sonnet.inputUsdPerMtok).toBe(3);
    expect(sonnet.outputUsdPerMtok).toBe(15);
    expect(sonnet.cacheReadUsdPerMtok).toBe(0.3);
    expect(sonnet.cacheWriteUsdPerMtok).toBe(3.75);

    const opus = resolveModelPrice("claude-opus-5-thinking-max-fast");
    expect(opus.inputUsdPerMtok).toBe(15);
    expect(opus.outputUsdPerMtok).toBe(75);
    expect(opus.cacheReadUsdPerMtok).toBe(1.5);
    expect(opus.cacheWriteUsdPerMtok).toBe(18.75);

    const gpt4o = resolveModelPrice("gpt-4o");
    expect(gpt4o.inputUsdPerMtok).toBe(2.5);
    expect(gpt4o.outputUsdPerMtok).toBe(10);
    expect(gpt4o.cacheReadUsdPerMtok).toBe(1.25);
    expect(gpt4o.cacheWriteUsdPerMtok).toBe(2.5);

    const dsR1 = resolveModelPrice("deepseek-r1");
    expect(dsR1.inputUsdPerMtok).toBe(0.55);
    expect(dsR1.outputUsdPerMtok).toBe(2.19);
    expect(dsR1.cacheReadUsdPerMtok).toBe(0.14);
    expect(dsR1.cacheWriteUsdPerMtok).toBe(0.55);

    const dsChat = resolveModelPrice("deepseek-chat");
    expect(dsChat.inputUsdPerMtok).toBe(0.14);
    expect(dsChat.outputUsdPerMtok).toBe(0.28);
    expect(dsChat.cacheReadUsdPerMtok).toBe(0.014);
    expect(dsChat.cacheWriteUsdPerMtok).toBe(0.14);

    const flash = resolveModelPrice("gemini-3.7-flash");
    expect(flash.inputUsdPerMtok).toBe(0.1);
    expect(flash.outputUsdPerMtok).toBe(0.4);
    expect(flash.cacheReadUsdPerMtok).toBe(0.025);
    expect(flash.cacheWriteUsdPerMtok).toBe(0.1);

    // Cursor 那条出图：新名字和老名字都查得到价。
    for (const id of ["cursor-image", "nano-banana-2", "cursor/cursor-image"]) {
      const img = resolveModelPrice(id);
      expect(img.mode, id).toBe("image");
      expect(img.usdPerImage?.default, id).toBe(0.04);
    }
  });

  it("resolves remote mesh prefixed models", () => {
    const meshSonnet = resolveModelPrice("node-a/claude-3-7-sonnet");
    expect(meshSonnet.inputUsdPerMtok).toBe(3);
    expect(meshSonnet.outputUsdPerMtok).toBe(15);
    expect(meshSonnet.cacheReadUsdPerMtok).toBe(0.3);
    expect(meshSonnet.cacheWriteUsdPerMtok).toBe(3.75);

    const meshDs = resolveModelPrice("test01/deepseek-r1");
    expect(meshDs.inputUsdPerMtok).toBe(0.55);
    expect(meshDs.outputUsdPerMtok).toBe(2.19);
  });

  it("flags fallback prices as estimates instead of passing them off as official", () => {
    const unknown = resolveModelPrice("kiro/some-unlisted-model");
    expect(unknown).toBe(FALLBACK_PRICE);
    expect(unknown.estimated).toBe(true);

    expect(resolveModelPrice("cursor/claude-sonnet-5").estimated).toBeFalsy();
    expect(resolveModelPrice("provider/kimi-k3").estimated).toBeFalsy();
    // auto 按请求调度，没有自己的单价：那一行就是兜底费率。
    expect(resolveModelPrice("cursor/auto").estimated).toBe(true);
  });

  it("matches the billing mode of the card's modality", () => {
    // 查不到的出图模型按张估，而不是拿 token 兜底价去标它。
    const unlistedImg = resolveModelPrice("grok/unlisted-imagine-model", "image");
    expect(unlistedImg).toBe(FALLBACK_IMAGE_PRICE);
    expect(unlistedImg.mode).toBe("image");
    expect(unlistedImg.estimated).toBe(true);

    // grok-imagine-image 已与 Rust 后端价目对齐（$0.04/张）。
    const grokImg = resolveModelPrice("grok/grok-imagine-image", "image");
    expect(grokImg.usdPerImage?.default).toBe(0.04);
    expect(grokImg.estimated).toBeFalsy();

    const known = resolveModelPrice("chatgpt/gpt-image-2", "image");
    expect(known.usdPerImage?.default).toBe(0.04);
    expect(known.estimated).toBeFalsy();

    // 已收录的视频模型按秒计费，未收录的返回无数字卡不编造。
    const grokVideo = resolveModelPrice("grok/grok-imagine-video-1.5", "video");
    expect(grokVideo.mode).toBe("video");
    expect(grokVideo.usdPerSecond?.default).toBe(0.05);
    expect(grokVideo.estimated).toBeFalsy();

    const unlistedVideo = resolveModelPrice("provider/unlisted-video-model", "video");
    expect(unlistedVideo.mode).toBe("video");
    expect(unlistedVideo.usdPerSecond).toBeUndefined();
    expect(unlistedVideo.estimated).toBeFalsy();

    expect(resolveModelPrice("chatgpt/gpt-5.4", "chat").inputUsdPerMtok).toBe(1.25);
    expect(resolveModelPrice("chatgpt/gpt-5.4", "chat").estimated).toBeFalsy();
    expect(resolveModelPrice("nano-banana-2", "chat")).toBe(FALLBACK_PRICE);
  });

  it("normalizes dots/hyphens and covers 2026 & domestic platform models accurately", () => {
    // 点/横杠互认 + Opus 4.6 官方档位
    const opus46 = resolveModelPrice("claude/claude-opus-4.6-effort-high", "chat");
    expect(opus46.estimated).toBeFalsy();
    expect(opus46.inputUsdPerMtok).toBe(5);
    expect(opus46.outputUsdPerMtok).toBe(25);

    // 智谱 / MiniMax / StepFun / Kimi / Qwen / 豆包 / DeepSeek V4 不再落入兜底估算
    for (const [id, expectedIn] of [
      ["zcode/glm-5.3", 1],
      ["zcode/glm-5.3-flash", 0.07],
      ["minimax/minimax-m3", 0.5],
      ["minimax/minimax-m2.7", 0.3],
      ["stepcode/step-5", 0.8],
      ["stepcode/step-3.7-flash", 0.1],
      ["kimi-work/k3d1-agent", 1.2],
      ["kimi-work/kimi-k2.7", 0.6],
      ["qoder/qwen3.8-max", 1.6],
      ["qoder/qwen3.6-flash", 0.05],
      ["doubao/doubao-2.1-pro", 0.45],
      ["doubao/doubao-2.1-lite", 0.08],
      ["deepseek/deepseek-v3.2", 0.28],
      ["deepseek/deepseek-v4-pro", 0.55],
      ["catpaw/longcat-2.0", 0.25],
      ["workbuddy/hy4-preview", 0.5],
      ["antigravity/gemini-3.1-pro", 2],
      ["chatgpt/gpt-4.1", 2],
      ["chatgpt/gpt-6.2-astra", 5],
    ] as const) {
      const p = resolveModelPrice(id, "chat");
      expect(p.estimated, id).toBeFalsy();
      expect(p.inputUsdPerMtok, id).toBe(expectedIn);
    }
  });

  it("formats prices cleanly", () => {
    expect(formatPrice(3)).toBe("3.00");
    expect(formatPrice(15)).toBe("15.00");
    expect(formatPrice(1.25)).toBe("1.25");
    expect(formatPrice(0.14)).toBe("0.14");
    expect(formatPrice(0.028)).toBe("0.028");
    expect(formatPrice(0.002)).toBe("0.002");
    expect(formatPrice(undefined)).toBe("0.00");
  });
});
