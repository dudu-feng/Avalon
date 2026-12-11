// 设置页的下拉选项与标签页定义（纯数据，无依赖）。

export const EMBEDDING_MODES = [
  { value: 'local', label: 'local（本地模型）' },
  { value: 'api', label: 'api（接口）' },
];
export const LOAD_MODES = [
  { value: 'lazy', label: 'lazy（懒加载）' },
  { value: 'eager', label: 'eager（常驻热加载）' },
];
export const SEARCH_MODES = [
  { value: 'semantic', label: 'semantic（语义）' },
  { value: 'keyword', label: 'keyword（关键词）' },
  { value: 'hybrid', label: 'hybrid（混合）' },
];
export const VECTOR_BACKENDS = [
  { value: 'memory', label: 'memory（自研轻量）' },
  { value: 'sqlite', label: 'sqlite（预留扩展）' },
];

export const ENABLED_OPTIONS = [
  { value: 'true', label: '启用' },
  { value: 'false', label: '停用' },
];
export const ZONES = [
  { value: '', label: '自动（由服务端判断）' },
  { value: 'cn', label: 'cn（国内优先）' },
  { value: 'intl', label: 'intl（海外优先）' },
];

export const TABS = [
  { value: 'model', label: '模型' },
  { value: 'vision', label: '视觉' },
  { value: 'embedding', label: '向量化' },
  { value: 'session', label: '会话' },
  { value: 'tools', label: '工具' },
  { value: 'channel', label: '渠道' },
  { value: 'storage', label: '存储' },
  { value: 'maintenance', label: '数据运维控制台' },
];
