use super::{Artifact, Selection};

// Keep these in sync with Get-DefaultWhisperManifest in scripts/install-whisper.ps1.
pub(super) const VERSION: &str = "v1.9.2";

#[cfg(windows)]
const CPU: Artifact<'static> = Artifact {
    name: "whisper-bin-x64.zip",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip",
    sha256: "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a",
};
#[cfg(not(windows))]
const CPU: Artifact<'static> = Artifact {
    name: "whisper-bin-ubuntu-x64.tar.gz",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-ubuntu-x64.tar.gz",
    sha256: "46811a3ecf584307480a220b9ef5ff81b7b22dc41577cbc274ce3afc61f753b1",
};
const CUDA: Artifact<'static> = Artifact {
    name: "whisper-cublas-12.4.0-bin-x64.zip",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-cublas-12.4.0-bin-x64.zip",
    sha256: "443110ddaad70d4290ab2e77179e31cf712035bbc4fad56bb4519a90c917b39c",
};
const TINY: Artifact<'static> = Artifact {
    name: "ggml-tiny-q5_1.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny-q5_1.bin",
    sha256: "818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7",
};
const SMALL: Artifact<'static> = Artifact {
    name: "ggml-small-q5_1.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin",
    sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
};
const TURBO: Artifact<'static> = Artifact {
    name: "ggml-large-v3-turbo-q5_0.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
    sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
};
const VAD: Artifact<'static> = Artifact {
    name: "ggml-silero-v6.2.0.bin",
    url: "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin",
    sha256: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
};

pub(super) fn select(model: &str, backend: &str) -> Result<Selection<'static>, String> {
    #[cfg(not(windows))]
    if backend == "cuda" {
        return Err("CUDA Whisper downloads are not available on Linux; use auto or cpu".into());
    }
    let (backend, binary) = match backend {
        "cpu" => ("cpu", CPU),
        "cuda" => ("cuda", CUDA),
        _ => return Err(format!("Unknown Whisper backend '{backend}'; expected cpu or cuda")),
    };
    let model = match model {
        "tiny" => TINY,
        "small" => SMALL,
        "turbo" => TURBO,
        _ => return Err(format!("Unknown Whisper model '{model}'; expected tiny, small, or turbo")),
    };
    Ok(Selection { backend, binary, model, vad: VAD })
}

pub(super) fn is_managed_model(name: &str) -> bool {
    [TINY.name, SMALL.name, TURBO.name].contains(&name)
}
