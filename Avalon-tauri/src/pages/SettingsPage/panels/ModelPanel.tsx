// 模型标签页：LLM 模型列表、全局调用参数与 Whisper。

import { Button, Card, Input } from '../../../components/ui';
import { ModelCard } from '../../../components/features/settings';
import type { AppConfig, ModelConfig } from '../../../types/config';
import { onNumber } from '../helpers';
import type { UpdateConfig } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
  addModel: () => void;
  updateModel: (index: number, next: ModelConfig) => void;
  removeModel: (index: number) => void;
  setActive: (name: string) => void;
}

export function ModelPanel({
  config,
  update,
  addModel,
  updateModel,
  removeModel,
  setActive,
}: Props) {
  return (
    <>
      <Card
        eyebrow="LLM 模型"
        title="模型调用列表"
        description="逐模型独立配置连接参数（url / key / modelname），切换「当前使用」的模型。"
      >
        <div className={styles.modelList}>
          {config.models.map((m, i) => (
            <ModelCard
              key={i}
              model={m}
              isActive={m.name === config.active_model}
              onChange={(next) => updateModel(i, next)}
              onRemove={() => removeModel(i)}
              onSetActive={() => setActive(m.name)}
            />
          ))}
        </div>
        <div className={styles.addRow}>
          <Button variant="secondary" size="sm" onClick={addModel}>
            + 添加模型
          </Button>
        </div>

        <div className={styles.subsection}>
          <h4 className={styles.subheading}>调用参数（全局共享）</h4>
          <div className={styles.grid}>
            <Input
              label="对话温度 chat_temperature"
              type="number"
              step="0.1"
              value={config.llm.chat_temperature}
              onChange={onNumber((n) => update('llm', { ...config.llm, chat_temperature: n }))}
            />
            <Input
              label="JSON 温度 json_temperature"
              type="number"
              step="0.1"
              value={config.llm.json_temperature}
              onChange={onNumber((n) => update('llm', { ...config.llm, json_temperature: n }))}
            />
            <Input
              label="超时秒数 timeout_secs"
              type="number"
              step="1"
              value={config.llm.timeout_secs}
              onChange={onNumber((n) => update('llm', { ...config.llm, timeout_secs: n }))}
            />
          </div>
        </div>
      </Card>

      <Card eyebrow="Whisper" title="语音转写" description="语音识别模型与设备。">
        <div className={styles.grid}>
          <Input
            label="模型 model_name"
            value={config.whisper.model_name}
            onChange={(e) =>
              update('whisper', { ...config.whisper, model_name: e.currentTarget.value })
            }
          />
          <Input
            label="设备 device"
            value={config.whisper.device}
            onChange={(e) =>
              update('whisper', { ...config.whisper, device: e.currentTarget.value })
            }
          />
        </div>
      </Card>
    </>
  );
}
