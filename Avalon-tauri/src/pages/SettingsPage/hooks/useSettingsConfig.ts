// 配置读取、字段更新与保存。

import { useCallback, useEffect, useRef, useState } from 'react';
import { getConfig, saveConfig } from '../../../lib/settingsApi';
import type { AppConfig } from '../../../types/config';
import type { MutateConfig, UpdateConfig } from '../types';

export function useSettingsConfig() {
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [dirty, setDirty] = useState(false);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const editVersion = useRef(0);
  const savingRef = useRef(false);

  useEffect(() => {
    getConfig()
      .then(setConfig)
      .catch((e) => setWarnings([`加载配置失败: ${e}`]));
  }, []);

  /** 恢复入口装载新的权威配置，同时作废此前提交的版本确认。 */
  const replaceLoaded = useCallback((next: AppConfig) => {
    editVersion.current++;
    setConfig(next);
    setWarnings([]);
    setDirty(false);
    setSaved(false);
  }, []);

  /** 所有配置改动都经这里：更新对象的同时维护「未保存」状态 */
  const mutate = useCallback<MutateConfig>((fn) => {
    editVersion.current++;
    setConfig((c) => (c ? fn(c) : c));
    setDirty(true);
    setSaved(false);
  }, []);

  const update = useCallback<UpdateConfig>(
    (key, value) => {
      mutate((c) => ({ ...c, [key]: value }));
    },
    [mutate],
  );

  async function reload(action: () => Promise<AppConfig>) {
    if (savingRef.current) return;
    const version = editVersion.current;
    savingRef.current = true;
    setSaving(true);
    try {
      const next = await action();
      if (version === editVersion.current) replaceLoaded(next);
      else {
        setConfig(c => c && ({ ...c, runtime_status: next.runtime_status }));
        setWarnings(['读取期间新增的修改已保留，请核对草稿后再保存。']);
      }
    } catch (e) {
      setWarnings([`配置操作失败。${String(e)}`]);
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  }

  async function handleSave() {
    if (!config || savingRef.current) return;
    const submittedVersion = editVersion.current;
    savingRef.current = true;
    setSaving(true);
    try {
      const warns = await saveConfig(config);
      setWarnings(warns);
      // 保存只确认当时提交的版本；等待期间的新编辑仍需保存。
      if (submittedVersion === editVersion.current) {
        setDirty(false);
        setSaved(true);
      }
    } catch (e) {
      setWarnings([`保存失败: ${e}`]);
    } finally {
      // 保存或外部冲突都会改变运行状态。只同步该字段，保留正在编辑的草稿。
      try {
        const { runtime_status } = await getConfig();
        setConfig(c => c && ({ ...c, runtime_status }));
      } catch {
        setWarnings(old => [...old, '暂时无法读取配置运行状态，请重新进入设置。']);
      }
      savingRef.current = false;
      setSaving(false);
    }
  }

  return { config, dirty, warnings, saving, saved, update, mutate, replaceLoaded, reload, handleSave };
}
