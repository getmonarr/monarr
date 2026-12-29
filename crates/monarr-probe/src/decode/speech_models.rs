//! Shared Whisper checkpoint selection for captions, spoken-language checks
//! and the memory-limited worker. Keep model names separate from user paths.
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const MIB: u64 = 1024 * 1024;
pub const BASE_SPEECH_MIB: u64 = 1536;
pub const TURBO_SPEECH_MIB: u64 = 14 * 1024;

pub const SPEECH_MODELS: &[&str] = &[
    "base",
    "small",
    "large-v3-turbo",
    "large-v3",
    "tiny",
    "medium",
    "large-v2",
    "large-v1",
];
// The old Large v3 and Turbo selections preferred Q5_0. Preserve that order.
const PRECISIONS: [&str; 6] = ["", "-q5_0", "-q5_1", "-q8_0", "-q4_0", "-q4_1"];

pub const SPEECH_BUILD_REQUIRED: &str =
    "Local speech requires a Monarr build with native-speech enabled.";
pub const SPEECH_CLI_RETIRED: &str =
    "The external Whisper executable is retired. Remove MONARR_WHISPER_CLI and set MONARR_WHISPER_MODELS to an absolute directory of multilingual APR or GGML weights.";
pub const SPEECH_DIRECTORY_REQUIRED: &str =
    "Set MONARR_WHISPER_MODELS to an absolute server folder containing multilingual APR or GGML weights.";

/// Pass only a known backend to isolated workers. A forced GPU run must
/// never silently fall back to the CPU in a benchmark or a server job.
pub fn speech_backend() -> Result<&'static str, &'static str> {
    match std::env::var("MONARR_SPEECH_BACKEND").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("auto" | "") => Ok("auto"),
        Ok("cpu") => Ok("cpu"),
        Ok("metal") if cfg!(all(target_os = "macos", target_arch = "aarch64")) => Ok("metal"),
        Ok("metal") => {
            Err("Metal speech requires Apple Silicon. Set MONARR_SPEECH_BACKEND to auto or cpu.")
        }
        _ => Err("Set MONARR_SPEECH_BACKEND to auto, cpu or metal."),
    }
}

/// Reject stale overrides explicitly. Do not silently run a different program
/// or change interpreter when an operator pinned the old executable.
pub fn speech_directory(native: bool) -> Result<PathBuf, &'static str> {
    if !native {
        return Err(SPEECH_BUILD_REQUIRED);
    }
    if std::env::var_os("MONARR_WHISPER_CLI").is_some() {
        return Err(SPEECH_CLI_RETIRED);
    }
    speech_backend()?;
    std::env::var_os("MONARR_WHISPER_MODELS")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .ok_or(SPEECH_DIRECTORY_REQUIRED)
}

/// Quantized weights expand to F32 in memory. Reserve the same headroom
/// regardless of disk size, including the decoder and temporary tensors.
#[derive(Clone, Copy, Debug)]
pub struct SpeechModel {
    pub width: usize,
    pub encoder_layers: usize,
    pub decoder_layers: usize,
    pub mels: usize,
    pub tokens: usize,
    pub kind: usize,
    pub max_bytes: u64,
    pub memory_mib: u64,
    matrix_type: Option<usize>,
}

impl SpeechModel {
    pub fn from_key(key: &str) -> Option<Self> {
        let (family, matrix_type) = match key.split_once("-q") {
            None => (key, None),
            Some((name, suffix)) => (
                name,
                Some(match suffix {
                    "4_0" => 2,
                    "4_1" => 3,
                    "5_0" => 6,
                    "5_1" => 7,
                    "8_0" => 8,
                    _ => return None,
                }),
            ),
        };
        let (width, layers, kind, max_mib, memory_mib) = match family {
            "tiny" => (384, 4, 0, 192, 1024),
            "base" => (512, 6, 2, 384, BASE_SPEECH_MIB),
            "small" => (768, 12, 4, 1100, 5 * 1024),
            "medium" => (1024, 24, 6, 1600, 14 * 1024),
            "large-v1" => (1280, 32, 9, 3200, 24 * 1024),
            "large-v2" => (1280, 32, 10, 3200, 24 * 1024),
            "large-v3" => (1280, 32, 11, 3200, 24 * 1024),
            "large-v3-turbo" => (1280, 32, 12, 1700, TURBO_SPEECH_MIB),
            _ => return None,
        };
        Some(Self {
            width,
            encoder_layers: layers,
            decoder_layers: if kind == 12 { 4 } else { layers },
            mels: if kind >= 11 { 128 } else { 80 },
            tokens: if kind >= 11 { 51866 } else { 51865 },
            kind,
            max_bytes: max_mib * MIB,
            memory_mib,
            matrix_type,
        })
    }

    pub fn from_filename(name: &str) -> Option<Self> {
        if let Some(key) = name
            .strip_prefix("ggml-")
            .and_then(|s| s.strip_suffix(".bin"))
        {
            Self::from_key(key)
        } else {
            match name.strip_suffix(".apr")? {
                key @ ("base" | "small") => Self::from_key(key),
                _ => None,
            }
        }
    }

    /// Check both dimensions and the expected matrix type. The original
    /// (unsuffixed) filenames can contain an explicitly quantized checkpoint.
    /// GGML file mode numbers and per-tensor type numbers differ.
    pub fn ggml_matrix_type(&self, words: &[u32; 12]) -> Option<usize> {
        let w = self.width as u32;
        if words[..11]
            != [
                0x67676d6c,
                self.tokens as u32,
                1500,
                w,
                w / 64,
                self.encoder_layers as u32,
                448,
                w,
                w / 64,
                self.decoder_layers as u32,
                self.mels as u32,
            ]
        {
            return None;
        }
        let dtype = match words[11] {
            0 | 1 => words[11] as usize,
            1002 | 2002 => 2,
            1003 | 2003 => 3,
            1008 | 2008 => 6,
            1009 | 2009 => 7,
            1007 | 2007 => 8,
            _ => return None,
        };
        self.matrix_type
            .is_none_or(|required| dtype == required)
            .then_some(dtype)
    }
}

pub fn speech_memory_mib(key: &str) -> Option<u64> {
    Some(SpeechModel::from_key(key)?.memory_mib)
}

/// Read only a fixed-size header here. The isolated worker rechecks every
/// tensor before inference. Symlinks and special files are never accepted.
pub fn native_whisper_checkpoint(path: &Path) -> bool {
    let Some(profile) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(SpeechModel::from_filename)
    else {
        return false;
    };
    let Ok(Some(mut file)) = crate::regular_file_nofollow(path) else {
        return false;
    };
    let mut bytes = [0; 48];
    if !file
        .metadata()
        .is_ok_and(|m| (64..=profile.max_bytes).contains(&m.len()))
        || file.read_exact(&mut bytes).is_err()
    {
        return false;
    }
    if path.extension().is_some_and(|s| s == "apr") {
        return bytes.starts_with(b"APR\0\x02");
    }
    let parts = bytes.as_chunks::<4>().0;
    profile
        .ggml_matrix_type(&std::array::from_fn(|i| u32::from_le_bytes(parts[i])))
        .is_some()
}

/// Choose a single exact model. A malformed preferred APR file must be fixed
/// or removed explicitly before falling back to another representation.
pub fn speech_checkpoint(dir: &Path, key: &str) -> Result<PathBuf, &'static str> {
    if !dir.is_absolute() || SpeechModel::from_key(key).is_none() {
        return Err("Choose a supported multilingual Whisper model.");
    }
    let mut path = dir.join(format!("ggml-{key}.bin"));
    if matches!(key, "base" | "small") {
        let apr = dir.join(format!("{key}.apr"));
        if apr.symlink_metadata().is_ok() {
            path = apr;
        }
    }
    if native_whisper_checkpoint(&path) {
        Ok(path)
    } else {
        Err("Missing or unsupported speech checkpoint. Use a regular multilingual APR v2 or GGML F16, F32, Q4_0, Q4_1, Q5_0, Q5_1 or Q8_0 file matching the selected model.")
    }
}

pub fn installed_speech_models(dir: &Path) -> Vec<String> {
    let mut models = Vec::new();
    for family in SPEECH_MODELS {
        let mut suffixes = PRECISIONS;
        if family.starts_with("large-v3") {
            suffixes.swap(0, 1);
        }
        for suffix in suffixes {
            let key = format!("{family}{suffix}");
            if speech_checkpoint(dir, &key).is_ok() {
                models.push(key);
            }
        }
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speech_model_headers_pin_shape_precision_and_worker_budget() {
        let mut header = [0x67676d6c, 51865, 1500, 512, 8, 6, 448, 512, 8, 6, 80, 1009];
        let base = SpeechModel::from_key("base-q5_1").unwrap();
        assert_eq!(base.ggml_matrix_type(&header), Some(7));
        assert_eq!(speech_memory_mib("base-q5_1"), Some(BASE_SPEECH_MIB));
        assert_eq!(
            speech_memory_mib("large-v3-turbo-q8_0"),
            Some(TURBO_SPEECH_MIB)
        );
        assert_eq!(speech_memory_mib("../base"), None);
        header[11] = 2008;
        assert_eq!(base.ggml_matrix_type(&header), None);
        header[11] = 2009;
        header[1] = 51864;
        assert_eq!(base.ggml_matrix_type(&header), None);
        assert!(SpeechModel::from_filename("ggml-base.en.bin").is_none());
        assert!(SpeechModel::from_filename("base-q4_1.apr").is_none());
    }
}
