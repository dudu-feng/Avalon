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
    update(
      'models',
      config.models.map((m, i) => (i === index ? next : m)),
    );
  }

  function removeModel(index: number) {
    if (!config) return;
    const target = config.models[index];
    requestConfirm({
      title: `删除模型「${target.name || '未命名'}」？`,
      description: '删除后将移除该模型的调用配置，若为当前使用模型会自动切换到下一项。',
      confirmText: '删除',
      danger: true,
      action: () => {
        const targetName = target.name;
        mutate((c) => {
          const models = c.models.filter((_, i) => i !== index);
          const activeModel =
            targetName === c.active_model ? (models[0]?.name ?? '') : c.active_model;
          return { ...c, models, active_model: activeModel };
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
