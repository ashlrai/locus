// The inspector and setup choices also work without JavaScript.
const initialPin = new URLSearchParams(location.search).get("pin");
for (const input of document.querySelectorAll('input[name="pin"]')) {
  if (input instanceof HTMLInputElement && input.value === initialPin) input.checked = true;
}

for (const button of document.querySelectorAll("button.copy")) {
  if (!(button instanceof HTMLButtonElement)) continue;
  const source = document.getElementById(button.dataset.target ?? "");
  const label = button.querySelector("span");
  if (!source || !label) continue;

  const clipboard = navigator.clipboard;
  const idleLabel = clipboard ? "Copy" : "Select";
  label.textContent = idleLabel;
  button.hidden = false;
  let reset = 0;

  button.addEventListener("click", async () => {
    let copied = false;
    if (clipboard) {
      try {
        await clipboard.writeText(source.textContent ?? "");
        copied = true;
      } catch {
        // Keep the command available for manual copy when permission is denied.
      }
    }
    if (!copied) {
      const range = document.createRange();
      range.selectNodeContents(source);
      const selection = window.getSelection();
      selection?.removeAllRanges();
      selection?.addRange(range);
    }
    label.textContent = copied ? "Copied" : "Copy selection";
    window.clearTimeout(reset);
    reset = window.setTimeout(() => { label.textContent = idleLabel; }, 1800);
  });
}
