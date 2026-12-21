const manifestInput = document.getElementById("manifest-url");
const copyBtn = document.getElementById("copy-btn");
const statusEl = document.getElementById("status");

const manifestUrl = `${window.location.origin}/manifest.json`;
manifestInput.value = manifestUrl;

let resetTimer = null;

copyBtn.addEventListener("click", async () => {
  try {
    await navigator.clipboard.writeText(manifestUrl);
    copyBtn.textContent = "Copied";
    copyBtn.classList.add("copied");
    statusEl.textContent = "";
    if (resetTimer) {
      clearTimeout(resetTimer);
    }
    resetTimer = setTimeout(() => {
      copyBtn.textContent = "Copy";
      copyBtn.classList.remove("copied");
      resetTimer = null;
    }, 1800);
  } catch {
    manifestInput.select();
    statusEl.textContent = "Select and copy the URL above.";
  }
});
