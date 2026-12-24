// 模型列表操作：新增、编辑、删除（带确认）与切换当前模型。

import type { AppConfig, ModelConfig } from '../../../types/config';
import type { ConfirmState, MutateConfig, UpdateConfig } from '../types';

export function useModelOperations(
  config: AppConfig | null,
  update: UpdateConfig,
  mutate: MutateConfig,
  requestConfirm: (state: ConfirmState) => void,
) {
  function addModel() {
    if (!config) return;
    update('models', [
      ...config.models,
      {
        name: '',
        url: '',
        key: '',
        modelname: '',
        supports_vision: false,
        tool_context_chain_merge: false,
      },
    ]);
  }

  function updateModel(index: number, next: ModelConfig) {
    if (!config) return;
    mutate((c) => {
      const previous = c.models[index];
      if (!previous) return c;
      return {
        ...c,
        models: c.models.map((m, i) => (i === index ? next : m)),
        active_model: c.active_model === previous.name ? next.name : c.active_model,
        vision: c.vision.model === previous.name
          ? { ...c.vision, model: next.name }
          : c.vision,
      };
    });
  }

  function removeModel(index: number) {
    if (!config) return;
    const target = config.models[index];
    requestConfirm({
      title: `删除模型「${target.name || '未命名'}」？`,
      description: '删除后将移除该模型。若为当前模型，将切换到下一项；若为指定视觉模型，将改为使用当前模型，请核对新的接收服务。',
      confirmText: '删除',
      danger: true,
      action: () => {
        const targetName = target.name;
        mutate((c) => {
          const models = c.models.filter((_, i) => i !== index);
          const activeModel =
            targetName === c.active_model ? (models[0]?.name ?? '') : c.active_model;
          return {
            ...c, models, active_model: activeModel,
            vision: c.vision.model === targetName ? { ...c.vision, model: '' } : c.vision,
          };
        });
      },
    });
  }

  function setActive(name: string) {
    if (name === config?.active_model) return;
    update('active_model', name);
  }

  return { addModel, updateModel, removeModel, setActive };
}
