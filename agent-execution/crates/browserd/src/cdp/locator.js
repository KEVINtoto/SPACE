// Invoked by the Rust caller with JSON-encoded arguments.
async (selector, interaction, values) => {
  const normalize = (value) => value.trim().replace(/\s+/g, " ");
  const label = (element) => {
    const labelledBy = element.getAttribute("aria-labelledby");
    if (labelledBy) {
      return labelledBy.split(/\s+/).map(id => document.getElementById(id)?.textContent ?? "").join(" ");
    }
    return element.getAttribute("aria-label")
      ?? (element.labels?.length ? Array.from(element.labels, label => label.textContent).join(" ") : null)
      ?? element.getAttribute("alt")
      ?? (element.matches("input[type=button],input[type=submit]") ? element.value : null)
      ?? element.textContent;
  };
  const role = (element) => {
    const explicit = element.getAttribute("role");
    if (explicit) return explicit.split(/\s+/)[0];
    if (element.matches("button,input[type=button],input[type=submit],input[type=reset]")) return "button";
    if (element.matches("a[href]")) return "link";
    if (element.matches("input[type=radio]")) return "radio";
    if (element.matches("input[type=checkbox]")) return "checkbox";
    if (element.matches("textarea,input:not([type]),input[type=text],input[type=email],input[type=tel],input[type=url]")) return "textbox";
    if (element.matches("select")) return element.multiple || element.size > 1 ? "listbox" : "combobox";
    if (element.matches("option")) return "option";
    if (element.matches("h1,h2,h3,h4,h5,h6")) return "heading";
    if (element.matches("img")) return "img";
    return "";
  };
  let elements;
  try {
    if (selector.startsWith("text=")) {
      const text = normalize(selector.slice(5));
      if (!text) return {error: "selector"};
      const matchingText = (element) => normalize(element.innerText ?? element.textContent).includes(text);
      elements = Array.from(document.querySelectorAll("body *")).filter(element =>
        matchingText(element) && !Array.from(element.children).some(matchingText));
    } else if (selector.startsWith("role=")) {
      const match = /^role=([a-z]+)(?:\[name=(?:"([^"]*)"|'([^']*)'|([^\]]+))\])?$/.exec(selector);
      if (!match) return {error: "selector"};
      const name = match[2] ?? match[3] ?? match[4];
      elements = Array.from(document.querySelectorAll("body *")).filter(element =>
        role(element) === match[1] && (name === undefined || normalize(label(element)) === name)
      );
    } else {
      elements = Array.from(document.querySelectorAll(selector));
    }
  } catch {
    return {error: "selector"};
  }
  const target = elements.find(element => {
    const style = getComputedStyle(element);
    return element.isConnected && element.getClientRects().length > 0 &&
      style.visibility === "visible" && !element.closest("[hidden],[inert],[aria-hidden=true]");
  });
  if (!target) return null;
  if (interaction === "visible") return {x: 0, y: 0, width: 1, height: 1};
  if (target.matches(":disabled") || target.closest("[aria-disabled=true]")) return null;
  if (interaction === "editable" &&
      (target.readOnly || !(target.isContentEditable || target.matches("textarea,input:not([type]),input[type=text],input[type=search],input[type=email],input[type=tel],input[type=url],input[type=password],input[type=number]")))) return null;
  target.scrollIntoView({behavior: "instant", block: "center", inline: "center"});
  const point = () => {
    if (!target.isConnected || getComputedStyle(target).visibility !== "visible") return null;
    const rect = target.getBoundingClientRect();
    const left = Math.max(rect.left, 0);
    const top = Math.max(rect.top, 0);
    const right = Math.min(rect.right, window.innerWidth);
    const bottom = Math.min(rect.bottom, window.innerHeight);
    if (right <= left || bottom <= top) return null;
    const x = (left + right) / 2;
    const y = (top + bottom) / 2;
    const hit = document.elementFromPoint(x, y);
    if (!hit || (hit !== target && !target.contains(hit))) return null;
    return {x, y, width: rect.width, height: rect.height};
  };
  await new Promise(requestAnimationFrame);
  const first = point();
  if (!first) return null;
  await new Promise(requestAnimationFrame);
  const current = point();
  if (!current || ["x", "y", "width", "height"].some(key =>
      Math.abs(first[key] - current[key]) > 0.5)) return null;
  if (interaction === "select") {
    if (!(target instanceof HTMLSelectElement) || (!target.multiple && values.length > 1)) {
      return {error: "selection"};
    }
    const available = Array.from(target.options).filter(option =>
      !option.disabled && !option.closest("optgroup:disabled"));
    const choices = values.map(value => available.find(option => option.value === value));
    if (choices.some(option => !option)) return {error: "selection"};
    if (choices.length === 0) target.selectedIndex = -1;
    else for (const option of target.options) option.selected = choices.includes(option);
    target.dispatchEvent(new Event("input", {bubbles: true}));
    target.dispatchEvent(new Event("change", {bubbles: true}));
  }
  return current;
}
