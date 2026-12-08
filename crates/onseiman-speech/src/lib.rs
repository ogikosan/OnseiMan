//! speech.cpp（MIT）の worker で ASR モデル（Haas-ja-v1.0 / Cohere Transcribe 2.0、ともに Apache-2.0）を動かす。
//!
//! - `engine`: `speech worker <モデル>` を 1 つ起動して、AI を読み込んだまま待たせ、JSON Lines でやりとりする
//! - `setup`: speech.cpp とモデルデータを、OnseiMan のフォルダの中に用意する（決まった版・確認用の値つき）

pub mod engine;
pub mod setup;

pub use engine::{keyword_lines, EngineError, SpeechEngine, TranscriptMode, MAX_SEGMENT_SEC};
pub use setup::AsrModel;
