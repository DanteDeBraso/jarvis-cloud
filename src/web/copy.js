const address = document.querySelector("#server");
const copy = document.querySelector("#copy");
const status = document.querySelector("#status");
const language = document.querySelector("#language");

const translations = {
  uk: {
    title: "Підключення · Jarvis Cloud",
    language: "Мова інтерфейсу",
    heading: "Підключи Jarvis",
    instructions: "У застосунку відкрий",
    navigation: "Налаштування → Jarvis Cloud → Сканувати QR-код",
    signin: "Відскануй код і підтвердь підключення. Потім відкрий розділ «Акаунт Jarvis», щоб увійти.",
    server: "Адреса сервера",
    copy: "Копіювати",
    qr: "QR-код з адресою сервера Jarvis Cloud",
    copied: "Адресу скопійовано.",
    selected: "Адресу виділено для копіювання."
  },
  en: {
    title: "Connect · Jarvis Cloud",
    language: "Interface language",
    heading: "Connect Jarvis",
    instructions: "In the app, open",
    navigation: "Settings → Jarvis Cloud → Scan QR code",
    signin: "Scan the code and confirm the connection. Then open Jarvis account to sign in.",
    server: "Server address",
    copy: "Copy",
    qr: "QR code containing the Jarvis Cloud server address",
    copied: "Address copied.",
    selected: "Address selected for copying."
  }
};

function setLanguage(value) {
  const current = value === "en" ? "en" : "uk";
  const messages = translations[current];
  language.value = current;
  language.setAttribute("aria-label", messages.language);
  document.documentElement.lang = current;
  document.title = messages.title;
  document.querySelector("#qr").alt = messages.qr;
  for (const item of document.querySelectorAll("[data-text]")) {
    item.textContent = messages[item.dataset.text];
  }
  status.textContent = "";
}

try { setLanguage(localStorage.getItem("jarvis.language")); }
catch { setLanguage("uk"); }

language.hidden = false;
language.addEventListener("change", () => {
  setLanguage(language.value);
  try { localStorage.setItem("jarvis.language", language.value); }
  catch { /* Continue with the current choice if storage is disabled. */ }
});
copy.hidden = false;
copy.addEventListener("click", async () => {
  try {
    await navigator.clipboard.writeText(address.value);
    status.textContent = translations[language.value].copied;
  } catch {
    address.focus();
    address.select();
    status.textContent = translations[language.value].selected;
  }
});
