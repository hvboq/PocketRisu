import type { SummarizationOutput, TextToAudioPipeline, FeatureExtractionPipeline, TextGenerationConfig, TextGenerationOutput, ImageToTextOutput } from '@huggingface/transformers';
import { unzip } from 'fflate';
import { loadAsset, saveAsset } from 'src/ts/globalApi.svelte';
import { selectSingleFile, asBuffer  } from 'src/ts/util';
import { v4 } from 'uuid';
let tfCache: Cache = null
let tfLoaded = false
let tfMap: { [key: string]: string } = {}
async function initTransformers() {
    if (tfLoaded) {
        return
    }
    const { env } = await import('@huggingface/transformers');
    tfCache = await caches.open('tfCache')
    // Models download straight from Hugging Face, never from RisuAI's mirror.
    // With allowLocalModels off, localModelPath is only a cache-key prefix:
    // models cached from the old mirror are still found, and uploaded VITS
    // files (tfMap in runVITS) resolve through customCache.match.
    env.localModelPath = "https://sv.risuai.xyz/transformers/"
    env.useBrowserCache = false
    env.useFSCache = false
    env.useCustomCache = true
    env.allowLocalModels = false
    env.customCache = {
        put: async (url: URL | string, response: Response) => {
            await tfCache.put(url, response)
        },
        match: async (url: URL | string) => {
            if (typeof url === 'string') {
                if (Object.keys(tfMap).includes(url)) {
                    const assetId = tfMap[url]
                    return new Response(asBuffer(await loadAsset(assetId)))
                }
            }
            return await tfCache.match(url)
        }
    }
    tfLoaded = true
    console.log('transformers loaded')
}

export const runTransformers = async (baseText: string, model: string, config: TextGenerationConfig, device: 'webgpu' | 'wasm' = 'wasm') => {
    await initTransformers()
    const { pipeline } = await import('@huggingface/transformers');
    let text = baseText
    let generator = await pipeline('text-generation', model, {
        device
    });
    let output = await generator(text, config) as TextGenerationOutput
    const outputOne = output[0]
    return outputOne
}

export const runSummarizer = async (text: string) => {
    await initTransformers()
    const { pipeline } = await import('@huggingface/transformers');
    let classifier = await pipeline("summarization", "Xenova/distilbart-cnn-6-6")
    const v = await classifier(text) as SummarizationOutput
    return v[0].summary_text
}

let extractor: FeatureExtractionPipeline = null
let lastEmbeddingModelQuery: string = ''
type EmbeddingModel = 'Xenova/all-MiniLM-L6-v2' | 'nomic-ai/nomic-embed-text-v1.5'
export const runEmbedding = async (texts: string[], model: EmbeddingModel = 'Xenova/all-MiniLM-L6-v2', device: 'webgpu' | 'wasm'): Promise<Float32Array[]> => {
    await initTransformers()
    console.log('running embedding')
    let embeddingModelQuery = model + device
    const { pipeline } = await import('@huggingface/transformers');
    if (!extractor || embeddingModelQuery !== lastEmbeddingModelQuery) {
        // Dispose old extractor
        if (extractor) {
            await extractor.dispose()
        }
        extractor = await pipeline<"feature-extraction">('feature-extraction', model, {
            // Default dtype for webgpu is fp32, so we can use q8, which is the default dtype in wasm.
            dtype: "q8",
            device: device,
            progress_callback: (progress) => {
                console.log(progress)
            }
        });
        lastEmbeddingModelQuery = embeddingModelQuery
        console.log('extractor loaded')
    }
    let result = await extractor(texts, { pooling: 'mean', normalize: true });
    console.log(texts, result)
    const data = result.data as Float32Array
    console.log(data)
    const lenPerText = data.length / texts.length
    let res: Float32Array[] = []
    for (let i = 0; i < texts.length; i++) {
        res.push(data.subarray(i * lenPerText, (i + 1) * lenPerText))
    }
    console.log(res)
    return res ?? [];
}

export const runImageEmbedding = async (dataurl: string) => {
    await initTransformers()
    const { pipeline } = await import('@huggingface/transformers');
    const captioner = await pipeline('image-to-text', 'Xenova/vit-gpt2-image-captioning');
    const output = await captioner(dataurl)
    return output as ImageToTextOutput
}

const MAX_IDLE_SYNTHESIZERS = 2

interface CachedSynthesizer {
    promise: Promise<TextToAudioPipeline>
    pipeline?: TextToAudioPipeline
    active: number
    disposed: boolean
}

const synthesizerCache = new Map<string, CachedSynthesizer>()

function disposeSynthesizerEntry(entry: CachedSynthesizer): void {
    if (entry.disposed || !entry.pipeline) return
    entry.disposed = true
    const disposable = entry.pipeline as { dispose?: () => Promise<void> | void }
    if (typeof disposable.dispose === 'function') {
        void Promise.resolve(disposable.dispose()).catch(() => {})
    }
}

function evictIdleSynthesizers(): void {
    const idleKeys: string[] = []
    for (const [key, entry] of synthesizerCache) {
        if (entry.active === 0) idleKeys.push(key)
    }
    while (idleKeys.length > MAX_IDLE_SYNTHESIZERS) {
        const oldestIdleKey = idleKeys.shift()
        if (oldestIdleKey === undefined) break
        const victim = synthesizerCache.get(oldestIdleKey)
        synthesizerCache.delete(oldestIdleKey)
        if (victim) disposeSynthesizerEntry(victim)
    }
}

export interface OnnxModelFiles {
    files: { [key: string]: string },
    id: string,
    name?: string
}

export const runVITS = async (text: string, modelData: string | OnnxModelFiles = 'Xenova/mms-tts-eng', signal?: AbortSignal) => {
    if (signal?.aborted) {
        return
    }
    await initTransformers()
    if (signal?.aborted) {
        return
    }
    const { WaveFile } = await import('wavefile')
    const { pipeline, env } = await import('@huggingface/transformers');
    if (signal?.aborted) {
        return
    }
    if (modelData === null) {
        return
    }
    const modelId = typeof modelData === 'string' ? modelData : modelData.id
    if (typeof modelData !== 'string') {
        const files = modelData.files
        const keys = Object.keys(files)
        for (const key of keys) {
            const fileURL = env.localModelPath + modelData.id + '/' + key
            tfMap[fileURL] = files[key]
            tfMap[location.origin + fileURL] = files[key]
        }
    }
    let entry = synthesizerCache.get(modelId)
    if (entry) {
        synthesizerCache.delete(modelId)
        synthesizerCache.set(modelId, entry)
    } else {
        const created: CachedSynthesizer = {
            promise: Promise.resolve(undefined as unknown as TextToAudioPipeline),
            active: 0,
            disposed: false,
        }
        created.promise = pipeline<"text-to-speech">('text-to-speech', modelId)
            .then((loaded) => {
                created.pipeline = loaded
                return loaded
            })
            .catch((err) => {
                if (synthesizerCache.get(modelId) === created) {
                    synthesizerCache.delete(modelId)
                }
                throw err
            })
        synthesizerCache.set(modelId, created)
        entry = created
    }
    entry.active += 1
    let out: Awaited<ReturnType<TextToAudioPipeline>>
    try {
        const synth = await entry.promise
        if (signal?.aborted) {
            return
        }
        out = await synth(text, {});
    } finally {
        entry.active -= 1
        evictIdleSynthesizers()
    }
    if (signal?.aborted) {
        return
    }
    const wav = new WaveFile();
    wav.fromScratch(1, out.sampling_rate, '32f', out.audio);
    const audioContext = new AudioContext();
    audioContext.decodeAudioData(asBuffer(wav.toBuffer().buffer), (decodedData) => {
        if (signal?.aborted) {
            void audioContext.close();
            return;
        }
        const sourceNode = audioContext.createBufferSource();
        sourceNode.buffer = decodedData;
        sourceNode.connect(audioContext.destination);
        sourceNode.start();
    });
}

export const registerOnnxModel = async (): Promise<OnnxModelFiles> => {
    const id = v4().replace(/-/g, '')

    const modelFile = await selectSingleFile(['zip'])

    if (!modelFile) {
        return
    }

    const unziped = await new Promise((res, rej) => {
        unzip(modelFile.data, {
            filter: (file) => {
                return file.name.endsWith('.onnx') || file.size < 10_000_000 || file.name.includes('.git')
            }
        }, (err, unzipped) => {
            if (err) {
                rej(err)
            }
            else {
                res(unzipped)
            }
        })
    })

    console.log(unziped)

    let fileIdMapped: { [key: string]: string } = {}

    const keys = Object.keys(unziped)
    for (let i = 0; i < keys.length; i++) {
        const key = keys[i]
        const file = unziped[key]
        const fid = await saveAsset(file)
        let url = key
        if (url.startsWith('/')) {
            url = url.substring(1)
        }
        fileIdMapped[url] = fid
    }

    return {
        files: fileIdMapped,
        name: modelFile.name,
        id: id,
    }

}
