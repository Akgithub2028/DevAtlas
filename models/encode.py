"""Bounded CPU worker for the pinned MiniLM and CLIP graphs."""
import io
import json
import os
from pathlib import Path
import sys

os.environ["TOKENIZERS_PARALLELISM"] = "false"
mode, pack, runtime = sys.argv[1:4]
sys.path.insert(0, runtime)

import numpy as np
import onnxruntime as ort

pack = Path(pack)
config = ort.SessionOptions()
config.intra_op_num_threads = 2
config.inter_op_num_threads = 1
config.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
config.enable_mem_pattern = False
config.add_session_config_entry("session.intra_op.allow_spinning", "0")
graph = {
    "minilm": "model_quantized.onnx",
    "clip-text": "text_model_quantized.onnx",
    "clip-image": "vision_model_quantized.onnx",
}[mode]
session = ort.InferenceSession(
    str(pack / "onnx" / graph), config, providers=["CPUExecutionProvider"]
)


if mode != "clip-image":
    from tokenizers import Tokenizer

    tokenizer = Tokenizer.from_file(str(pack / "tokenizer.json"))
    tokenizer.no_truncation()
    tokenizer.no_padding()
    tokenizer.enable_truncation(max_length=256 if mode == "minilm" else 77)
    if mode == "minilm":
        tokenizer.enable_padding(pad_id=0, pad_token="[PAD]")
    else:
        tokenizer.enable_padding(length=77, pad_id=49407, pad_token="<|endoftext|>")

def encode(payload):
    if mode == "clip-image":
        from PIL import Image

        Image.MAX_IMAGE_PIXELS = 4_000_000
        raw = payload
        if len(raw) > 8 * 1024 * 1024:
            raise ValueError("image input exceeds the worker limit")
        with Image.open(io.BytesIO(raw), formats=("PNG", "JPEG", "WEBP")) as image:
            if image.width * image.height > 4_000_000:
                raise ValueError("image exceeds the pixel limit")
            width = image.width * 224 // min(image.width, image.height)
            height = image.height * 224 // min(image.width, image.height)
            rgb = image.convert("RGB")
            if max(width, height) > 4096:
                edge = min(rgb.size)
                x, y = (rgb.width - edge) // 2, (rgb.height - edge) // 2
                rgb = rgb.crop((x, y, x + edge, y + edge))
                width = height = 224
            resized = rgb.resize((width, height), Image.Resampling.BICUBIC)
            left, top = (width - 224) // 2, (height - 224) // 2
            pixels = np.asarray(resized.crop((left, top, left + 224, top + 224)), dtype=np.float32) / 255.0
        params = json.loads((pack / "preprocessor_config.json").read_text())
        pixels = (pixels - np.array(params["image_mean"], dtype=np.float32)) / np.array(
            params["image_std"], dtype=np.float32
        )
        vector, = session.run(["image_embeds"], {"pixel_values": pixels.transpose(2, 0, 1)[None, :]})
        truncated = [False]
    else:
        texts = json.loads(payload)
        if (not isinstance(texts, list) or not 1 <= len(texts) <= 24
                or any(not isinstance(t, str) or len(t) > 3072 for t in texts)):
            raise ValueError("invalid text batch")
        batch = tokenizer.encode_batch(texts)
        truncated = [bool(e.overflowing) for e in batch]
        mask = np.array([e.attention_mask for e in batch], dtype=np.int64)
        inputs = {
            "input_ids": np.array([e.ids for e in batch], dtype=np.int64),
            "attention_mask": mask,
            "token_type_ids": np.array([e.type_ids for e in batch], dtype=np.int64),
        }
        feed = {item.name: inputs[item.name] for item in session.get_inputs()}
        if mode == "minilm":
            hidden, = session.run(["last_hidden_state"], feed)
            vector = (hidden * mask[:, :, None]).sum(axis=1) / mask.sum(axis=1)[:, None]
        else:
            vector, = session.run(["text_embeds"], feed)

    vector = vector.astype(np.float32)
    norm = np.linalg.norm(vector, axis=1, keepdims=True)
    if not np.isfinite(vector).all() or np.any(norm <= 1e-10):
        raise ValueError("invalid encoder output")
    return json.dumps({"vectors": (vector / norm).tolist(), "truncated": truncated}, allow_nan=False)


if len(sys.argv) > 4 and sys.argv[4] == "resident":
    while line := sys.stdin.buffer.readline(128 * 1024 + 1):
        if len(line) > 128 * 1024:
            raise ValueError("encoder input exceeds the protocol bound")
        print(encode(line), flush=True)
else:
    limit = 8 * 1024 * 1024 if mode == "clip-image" else 128 * 1024
    print(encode(sys.stdin.buffer.read(limit + 1)), flush=True)
