def benchmark_fp16():
    """Sample fixture. FP16 inference failed on CUDA:0."""
    return {"phase": "fp16", "device": "cpu", "simulated_error": "CUDA out of memory"}
