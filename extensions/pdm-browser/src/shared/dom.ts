export function element<K extends keyof HTMLElementTagNameMap>(tag: K, text = '', className = '') {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  if (className) node.className = className;
  return node;
}
export function button(text: string, action: () => void, className = '') {
  const node = element('button', text, className);
  node.type = 'button';
  node.onclick = action;
  return node;
}
