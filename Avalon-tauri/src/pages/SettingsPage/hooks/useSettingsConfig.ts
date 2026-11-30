// 配置读取、字段更新与保存。

import { useCallback, useEffect, useState } from 'react';
import { getConfig, saveConfig } from '../../../lib/settingsApi';
import type { AppConfig } from '../../../types/config';
import type { MutateConfig, UpdateConfig } from '../types';

export function useSettingsConfig() {
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [dirty, setDirty] = useState(false);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);

  useEffect(() => {
    getConfig()
      .then(setConfig)
      .catch((e) => setWarnings([`加载配置失败: ${e}`]));
  }, []);

  /** 所有配置改动都经这里：更新对象的同时维护「未保存」状态 */
  const mutate = useCallback<MutateConfig>((fn) => {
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

  async function handleSave() {
    if (!config) return;
    setSaving(true);
    try {
      const warns = await saveConfig(config);
      setWarnings(warns);
      setDirty(false);
      setSaved(true);
    } catch (e) {
      setWarnings([`保存失败: ${e}`]);
    } finally {
      setSaving(false);
    }
  }

  return { config, dirty, warnings, saving, saved, update, mutate, handleSave };
}
