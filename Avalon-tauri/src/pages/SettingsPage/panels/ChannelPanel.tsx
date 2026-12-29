// 渠道标签页：飞书 / QQ / 企业微信对接配置与通讯录。

import {
  ContactsSettings,
  FeishuSettings,
  QqSettings,
  WecomSettings,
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
      <WecomSettings
        config={config.wecom ?? { enabled: false, bot_id: '', secret: '' }}
        onChange={(next) => update('wecom', next)}
        dirty={dirty}
      />
      <ContactsSettings />
    </>
  );
}
