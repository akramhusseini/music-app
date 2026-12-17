import init from "./music_web.js";

init().catch((error) => {
  const login = document.getElementById("login-error");
  if (login) {
    login.textContent = "Failed to load the app: " + String(error);
  }
});
