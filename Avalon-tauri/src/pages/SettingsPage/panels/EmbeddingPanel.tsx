// 向量化标签页：Embedding 模型与加载时机。

import { Card, Dropdown, Input } from '../../../components/ui';
import type { AppConfig, EmbeddingLoadMode, EmbeddingMode } from '../../../types/config';
import { EMBEDDING_MODES, LOAD_MODES } from '../constants';
import type { UpdateConfig } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
}

export function EmbeddingPanel({ config, update }: Props) {
  return (
    <Card eyebrow="Embedding" title="向量化" description="文本嵌入模型与加载时机。">
      <div className={styles.grid}>
        <Dropdown
          label="模式 mode"
          options={EMBEDDING_MODES}
          value={config.embedding.mode}
          onChange={(v) => update('embedding', { ...config.embedding, mode: v as EmbeddingMode })}
        />
        <Dropdown
          label="加载时机 load_mode"
          options={LOAD_MODES}
          value={config.embedding.load_mode}
          onChange={(v) =>
            update('embedding', { ...config.embedding, load_mode: v as EmbeddingLoadMode })
          }
        />
        <Input
          label="本地模型 local_model"
          value={config.embedding.local_model}
          onChange={(e) =>
            update('embedding', { ...config.embedding, local_model: e.currentTarget.value })
          }
        />
        <Input
          label="设备 device"
          value={config.embedding.device}
          onChange={(e) =>
            update('embedding', { ...config.embedding, device: e.currentTarget.value })
          }
        />
        <Input
          label="API Key api_key"
          type="password"
          value={config.embedding.api_key}
          onChange={(e) =>
            update('embedding', { ...config.embedding, api_key: e.currentTarget.value })
          }
        />
        <Input
          label="API 模型 api_model"
          value={config.embedding.api_model}
          onChange={(e) =>
            update('embedding', { ...config.embedding, api_model: e.currentTarget.value })
          }
        />
        <Input
          label="API 地址 api_base_url"
          value={config.embedding.api_base_url}
          onChange={(e) =>
            update('embedding', { ...config.embedding, api_base_url: e.currentTarget.value })
          }
        />
      </div>
    </Card>
  );
}
