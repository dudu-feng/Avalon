//! 渠道主人限时配对码
//!
//! 飞书、QQ、企业微信共用同一规则：8 位数字（保留前导零）、5 分钟有效、
//! 最多 5 次错误尝试、仅对应渠道和当前连接实例的私聊可用、一次性、重新生成
//! 使旧码失效、断开或切换配置后失效。配对码只保存在内存中。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rand::Rng;
use serde::Serialize;

pub const CODE_TTL_SECS: u64 = 300;
pub const MAX_ATTEMPTS: u8 = 5;

/// 渠道设置页展示的绑定与配对状态
#[derive(Debug, Clone, Serialize, Default)]
pub struct ChannelBinding {
    pub bound: bool,
    pub owner_id: Option<String>,
    pub code: Option<String>,
    pub expires_in: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingError {
    /// 当前没有有效配对码（未生成、已过期、已用尽或已失效）
    Inactive,
    /// 配对码不匹配；错误次数达到上限后当前码随即失效
    Invalid,
    /// 配对码正确，但写入通讯录失败；配对码保留，不授予主人身份
    Bind(String),
}

impl PairingError {
    /// 发给外部渠道用户的固定文案，不披露通讯录细节或存储错误。
    pub fn channel_reply(&self) -> &'static str {
        match self {
            Self::Inactive | Self::Invalid => "配对无效或已过期，请在 Avalon 桌面重新生成配对码。",
            Self::Bind(_) => "绑定未保存，请在 Avalon 桌面检查通讯录状态。",
        }
    }
}

struct Code {
    code: String,
    until: Instant,
    attempts: u8,
}

/// 单个渠道当前连接实例的配对码槽位
pub struct ChannelPairing {
    slot: Mutex<Option<Code>>,
}

impl Default for ChannelPairing {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelPairing {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Code>> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 忽略平台与连通性检查，直接生成新码；调用方负责确认在线与未绑定。
    pub fn issue(&self) -> ChannelBinding {
        let code = format!("{:08}", rand::rng().random_range(0..100_000_000u32));
        let until = Instant::now() + Duration::from_secs(CODE_TTL_SECS);
        *self.lock() = Some(Code {
            code: code.clone(),
            until,
            attempts: 0,
        });
        ChannelBinding {
            bound: false,
            owner_id: None,
            code: Some(code),
            expires_in: CODE_TTL_SECS,
        }
    }

    /// 查看当前配对状态；过期码在读取时清理。
    pub fn view(&self, bound: bool, owner_id: Option<String>) -> ChannelBinding {
        let mut slot = self.lock();
        if slot.as_ref().is_some_and(|p| p.until <= Instant::now()) {
            *slot = None;
        }
        ChannelBinding {
            bound,
            owner_id,
            code: slot.as_ref().map(|p| p.code.clone()),
            expires_in: slot
                .as_ref()
                .map(|p| p.until.saturating_duration_since(Instant::now()).as_secs())
                .unwrap_or(0),
        }
    }

    pub fn has_active(&self) -> bool {
        let mut slot = self.lock();
        if slot.as_ref().is_some_and(|p| p.until <= Instant::now()) {
            *slot = None;
        }
        slot.is_some()
    }

    /// 作废当前配对码
    pub fn reset(&self) {
        *self.lock() = None;
    }

    /// 校验配对码并在同一把锁内执行绑定；只有绑定成功才作废配对码。
    pub fn bind<F>(&self, input: &str, bind: F) -> Result<(), PairingError>
    where
        F: FnOnce() -> anyhow::Result<()>,
    {
        let input = input.trim();
        let mut slot = self.lock();
        let Some(active) = slot.as_mut() else {
            return Err(PairingError::Inactive);
        };
        if active.until <= Instant::now() {
            *slot = None;
            return Err(PairingError::Inactive);
        }
        if active.attempts >= MAX_ATTEMPTS {
            *slot = None;
            return Err(PairingError::Inactive);
        }
        if active.code != input {
            active.attempts += 1;
            if active.attempts >= MAX_ATTEMPTS {
                *slot = None;
            }
            return Err(PairingError::Invalid);
        }
        bind().map_err(|e| PairingError::Bind(format!("{e:#}")))?;
        *slot = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn code_is_eight_digits_with_leading_zeros() {
        let pairing = ChannelPairing::new();
        for _ in 0..50 {
            let binding = pairing.issue();
            let code = binding.code.unwrap();
            assert_eq!(code.len(), 8);
            assert!(code.bytes().all(|b| b.is_ascii_digit()));
            assert_eq!(binding.expires_in, CODE_TTL_SECS);
        }
    }

    #[test]
    fn code_is_single_use_and_replacement_invalidates_old() {
        let pairing = ChannelPairing::new();
        let first = pairing.issue().code.unwrap();
        let second = pairing.issue().code.unwrap();
        let called = AtomicBool::new(false);
        assert_eq!(
            pairing.bind(&first, || {
                called.store(true, Ordering::SeqCst);
                Ok(())
            }),
            Err(PairingError::Invalid)
        );
        if first == second {
            // 极小概率同码：重新生成一次以保证测试语义
            let second = pairing.issue().code.unwrap();
            assert!(pairing
                .bind(&second, || {
                    called.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .is_ok());
        } else {
            assert!(!called.load(Ordering::SeqCst));
            assert!(pairing
                .bind(&second, || {
                    called.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .is_ok());
        }
        assert!(called.load(Ordering::SeqCst));
        assert_eq!(
            pairing.bind(&second, || {
                called.store(true, Ordering::SeqCst);
                Ok(())
            }),
            Err(PairingError::Inactive)
        );
    }

    #[test]
    fn five_wrong_attempts_exhaust_code() {
        let pairing = ChannelPairing::new();
        let code = pairing.issue().code.unwrap();
        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(pairing.bind("bad", || Ok(())), Err(PairingError::Invalid));
        }
        assert!(!pairing.has_active());
        assert_eq!(pairing.bind(&code, || Ok(())), Err(PairingError::Inactive));
    }

    #[test]
    fn failed_save_keeps_code_and_reset_clears_it() {
        let pairing = ChannelPairing::new();
        let code = pairing.issue().code.unwrap();
        assert!(matches!(
            pairing.bind(&code, || anyhow::bail!("disk full")),
            Err(PairingError::Bind(_))
        ));
        assert!(pairing.has_active());
        assert!(pairing.bind(&code, || Ok(())).is_ok());
        assert!(!pairing.has_active());
        pairing.issue();
        pairing.reset();
        assert!(!pairing.has_active());
    }

    #[test]
    fn expired_code_is_inactive() {
        let pairing = ChannelPairing::new();
        let code = pairing.issue().code.unwrap();
        pairing.lock().as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        assert!(!pairing.has_active());
        assert_eq!(pairing.bind(&code, || Ok(())), Err(PairingError::Inactive));
    }
}
