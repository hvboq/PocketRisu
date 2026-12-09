import { Mutex } from '../mutex'
import type {
  ChatCompletionMessageParam,
  ChatCompletionRequestNonStreaming,
  MLCEngine
} from "@mlc-ai/web-llm";

const engineLock = new Mutex()
let engine: MLCEngine = null;
let lastModel: string = null;

export async function chatCompletion(
  messages: { role: string; content: string }[],
  model: string,
  config: Record<string, any>,
  signal?: AbortSignal,
): Promise<string> {
  return engineLock.runExclusive(async () => {
    try {
      signal?.throwIfAborted();
      if (!engine || lastModel !== model) {
        if (engine) { await engine.unload(); engine = null; lastModel = null }

        const initProgressCallback = (progress) => {
          console.log("[WebLLM]", progress);
        };

        const { CreateMLCEngine } = await import("@mlc-ai/web-llm");

        engine = await CreateMLCEngine(
          model,
          {
            initProgressCallback,
          },
          { context_window_size: 16384 }
        );

        lastModel = model;
      }
      // shortcut: initialization runs to completion, upgrade when WebLLM can abort model loading.
      signal?.throwIfAborted();

      const request: ChatCompletionRequestNonStreaming = {
        messages: messages as ChatCompletionMessageParam[],
        temperature: 0,
        max_tokens: 4096,
        ...config,
      };
      const activeEngine = engine;
      const interrupt = () => { void activeEngine.interruptGenerate(); };
      signal?.addEventListener("abort", interrupt, { once: true });
      try {
        const completion = await activeEngine.chat.completions.create(request);
        signal?.throwIfAborted();
        return completion.choices[0].message.content;
      } finally {
        signal?.removeEventListener("abort", interrupt);
        if (signal?.aborted) {
          // WebLLM keeps the interrupt flag set for later non-streaming calls.
          engine = null;
          lastModel = null;
          await activeEngine.unload();
        }
      }
    } catch (error) {
      if (error instanceof Error) {
        throw error;
      }

      throw new Error(JSON.stringify(error));
    }
  })
}

export async function unloadEngine(): Promise<void> {
  await engineLock.runExclusive(async () => {
    if (!engine) return
    await engine.unload()
    engine = null
    lastModel = null
  })
}
