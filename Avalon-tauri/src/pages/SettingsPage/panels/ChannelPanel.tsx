// 渠道标签页：飞书 / QQ 对接配置与通讯录。

import {
  ContactsSettings,
  FeishuSettings,
  QqSettings,
} from '../../../components/features/settings';
import type { AppConfig } from '../../../types/config';
import type { UpdateConfig } from '../types';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
  dirty: boolean;
}

export function ChannelPanel({ config, update, dirty }: Props) {
  return (
    <>
      <FeishuSettings
        config={config.feishu}
        onChange={(next) => update('feishu', next)}
        dirty={dirty}
      />
      <QqSettings config={config.qq} onChange={(next) => update('qq', next)} dirty={dirty} />
      <ContactsSettings />
    </>
  );
}
