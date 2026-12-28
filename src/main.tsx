import React from "react";
import ReactDOM from "react-dom/client";
import { App } from "./App";
import "./styles/globals.css";
import { ensurePhonePaired, isPhoneBridge } from "./bridge-client";

async function boot() {
  if (isPhoneBridge()) await ensurePhonePaired();
  ReactDOM.createRoot(document.getElementById("root")!).render(
    <React.StrictMode>
      <App />
    </React.StrictMode>
  );
}

void boot();
