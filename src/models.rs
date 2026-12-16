//! 받아쓰기(Cohere Transcribe 2) 모델 관리: 설치 여부 확인, 앱 안에서 내려받기, 불러오기.
//! 서버는 모델 없이도 먼저 뜨고, 모델은 백그라운드에서 불러오거나 내려받는다.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::transcribe::Transcriber;

pub struct ModelInfo {
    pub key: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub size_mb: u32,
    pub label: &'static str,
}

/// 선호 순서. 여러 개가 설치되어 있으면 앞의 것을 쓴다.
/// transcribe.cpp가 배포하는 GGUF를 리비전 고정 주소로 받는다.
pub const MODELS: &[ModelInfo] = &[
    ModelInfo {
        key: "cohere-transcribe-2.0-q8_0",
        file: "cohere-transcribe-2.0-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-gguf/resolve/c5ee570b152bafdede71a08da15a10526d889209/cohere-transcribe-2.0-Q8_0.gguf",
        size_mb: 2244,
        label: "Cohere Transcribe 2 · 정확도 우선 (Apple Silicon Mac 권장)",
    },
    ModelInfo {
        key: "cohere-transcribe-2.0-nano-q8_0",
        file: "cohere-transcribe-2.0-nano-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/e964315c3683c5c767418452ccce0819f455ac11/cohere-transcribe-2.0-nano-Q8_0.gguf",
        size_mb: 504,
        label: "Cohere Transcribe 2 Nano · 가벼움 (Windows·저사양 PC 권장)",
    },
];

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelStatus {
    Loading { model: String },
    Ready { model: String },
    Missing,
    Downloading { model: String, downloaded: u64, total: u64 },
    Failed { error: String },
}

#[derive(Serialize)]
pub struct ModelChoice {
    key: &'static str,
    label: &'static str,
    size_mb: u32,
    installed: bool,
}

pub struct ModelSlot {
    models_dir: PathBuf,
    language: String,
    /// `TRANSCRIBE_MODEL`로 직접 지정한 모델 파일.
    override_model: Option<PathBuf>,
    inner: RwLock<(ModelStatus, Option<Arc<Transcriber>>)>,
}

impl ModelSlot {
    pub fn new(models_dir: PathBuf, language: String, override_model: Option<PathBuf>) -> Arc<ModelSlot> {
        Arc::new(ModelSlot {
            models_dir,
            language,
            override_model,
            inner: RwLock::new((ModelStatus::Missing, None)),
        })
    }

    pub fn status(&self) -> ModelStatus {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    pub fn transcriber(&self) -> Option<Arc<Transcriber>> {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    /// 불러오는 중이거나 내려받는 중이면 true. 받아쓰기 대기열은 이때 기다린다.
    pub fn is_preparing(&self) -> bool {
        matches!(self.status(), ModelStatus::Loading { .. } | ModelStatus::Downloading { .. })
    }

    fn set(&self, status: ModelStatus, transcriber: Option<Arc<Transcriber>>) {
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = (status, transcriber);
    }

    pub fn choices(&self) -> Vec<ModelChoice> {
        MODELS
            .iter()
            .map(|m| ModelChoice {
                key: m.key,
                label: m.label,
                size_mb: m.size_mb,
                installed: self.models_dir.join(m.file).is_file(),
            })
            .collect()
    }

    fn installed_model(&self) -> Option<PathBuf> {
        if let Some(p) = &self.override_model {
            return Some(p.clone());
        }
        MODELS.iter().map(|m| self.models_dir.join(m.file)).find(|p| p.is_file())
    }

    /// 설치된 모델을 불러온다. 없으면 `Missing` 상태가 된다.
    pub async fn load(self: Arc<Self>) {
        let Some(model) = self.installed_model() else {
            self.set(ModelStatus::Missing, None);
            return;
        };
        let name = model.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.set(ModelStatus::Loading { model: name.clone() }, None);
        tracing::info!("받아쓰기 모델 불러오는 중: {}", model.display());

        let lang = self.language.clone();
        let result = tokio::task::spawn_blocking(move || Transcriber::load(&model, &lang)).await;
        match result {
            Ok(Ok(t)) => {
                tracing::info!("받아쓰기 모델 준비됨: {name}");
                self.set(ModelStatus::Ready { model: name }, Some(Arc::new(t)));
            }
            Ok(Err(e)) => self.set(ModelStatus::Failed { error: format!("{e:#}") }, None),
            Err(e) => self.set(ModelStatus::Failed { error: e.to_string() }, None),
        }
    }

    /// 모델을 내려받은 뒤 불러온다.
    pub async fn download(self: Arc<Self>, client: reqwest::Client, key: String) {
        let Some(info) = MODELS.iter().find(|m| m.key == key) else {
            self.set(ModelStatus::Failed { error: format!("알 수 없는 모델입니다: {key}") }, None);
            return;
        };
        let result = async {
            tokio::fs::create_dir_all(&self.models_dir).await?;
            let target = self.models_dir.join(info.file);
            if !target.is_file() {
                self.fetch(&client, info.url, &target, info.file).await?;
            }
            anyhow::Ok(())
        }
        .await;

        match result {
            Ok(()) => self.load().await,
            Err(e) => {
                tracing::error!("모델 내려받기 실패: {e:#}");
                self.set(ModelStatus::Failed { error: format!("모델 내려받기 실패: {e:#}") }, None);
            }
        }
    }

    async fn fetch(&self, client: &reqwest::Client, url: &str, dest: &Path, label: &str) -> Result<()> {
        let resp = client.get(url).send().await.context("내려받기 서버에 연결하지 못했습니다")?;
        if !resp.status().is_success() {
            bail!("내려받기 실패 ({})", resp.status());
        }
        let total = resp.content_length().unwrap_or(0);
        let part = dest.with_extension("part");
        let mut file = tokio::fs::File::create(&part).await?;
        let mut downloaded = 0u64;
        let mut stream = resp.bytes_stream();
        self.set(ModelStatus::Downloading { model: label.into(), downloaded, total }, None);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("내려받는 중 연결이 끊겼습니다")?;
            file.write_all(&chunk).await?;
            downloaded += chunk.len() as u64;
            self.set(ModelStatus::Downloading { model: label.into(), downloaded, total }, None);
        }
        file.flush().await?;
        drop(file);
        if total > 0 && downloaded != total {
            let _ = tokio::fs::remove_file(&part).await;
            bail!("파일이 덜 받아졌습니다 ({downloaded}/{total} 바이트)");
        }
        tokio::fs::rename(&part, dest).await?;
        Ok(())
    }
}
