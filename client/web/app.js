(() => {
  const $ = (s) => document.querySelector(s);
  const $$ = (s) => Array.from(document.querySelectorAll(s));

  let state = { history: [], candidates: [] };
  let selectedIdx = -1;
  let dictData = { replacements: {}, snippets: {}, hotwords: [], fillers: [], builtin_off: [], default_fillers: [], builtin_terms: {} };

  function toast(msg, kind = "ok") {
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    el.textContent = msg;
    $("#toasts").appendChild(el);
    setTimeout(() => el.remove(), 2600);
  }

  // 確認の窓。押されたボタンで true / false を返す（Esc・外側は「キャンセル」と同じ）
  function askConfirm(title, message, okLabel = "OK", cancelLabel = "キャンセル") {
    const dlg = $("#confirm-modal");
    return new Promise((resolve) => {
      $("#cm-title").textContent = title;
      $("#cm-msg").textContent = message;
      $("#cm-ok").textContent = okLabel;
      $("#cm-cancel").textContent = cancelLabel;
      let answered = false;
      const finish = (v) => {
        if (answered) return;
        answered = true;
        $("#cm-ok").onclick = $("#cm-cancel").onclick = null;
        dlg.removeEventListener("close", onClose);
        if (dlg.open) dlg.close();
        resolve(v);
      };
      const onClose = () => finish(false);
      $("#cm-ok").onclick = () => finish(true);
      $("#cm-cancel").onclick = () => finish(false);
      dlg.addEventListener("close", onClose);
      dlg.showModal();
      $("#cm-ok").focus();
    });
  }
  const confirmOpen = () => $("#confirm-modal").open;

  // ボタンつきのお知らせ（「元に戻す」など）。少し長めに出す
  function toastAction(msg, label, onClick, ms = 6000) {
    const el = document.createElement("div");
    el.className = "toast ok toast-action";
    const span = document.createElement("span");
    span.textContent = msg;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn sm";
    btn.textContent = label;
    btn.addEventListener("click", async () => {
      el.remove();
      await onClick();
    });
    el.append(span, btn);
    $("#toasts").appendChild(el);
    setTimeout(() => el.remove(), ms);
  }

  async function api(path, body = null) {
    const opt = body === null
      ? { method: "GET", credentials: "same-origin" }
      : { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
    const res = await fetch(path, opt);
    const data = await res.json();
    if (!res.ok || data.ok === false) throw new Error(data.error || `HTTP ${res.status}`);
    return data;
  }

  // ---- Theme ----
  let themeLoadedFromServer = false;
  $("#theme-btn").addEventListener("click", () => {
    const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    try { localStorage.setItem("onseiman.theme", next); } catch {}
    api("/api/theme", { theme: next }).catch(() => {});
    applyHelpImages();
  });

  // 使い方ページのカプセルの絵を、ライト／ダークに合わせる（表示時のみ読み込む）
  function applyHelpImages(forceLoad = false) {
    const view = $("#view-help");
    if (!forceLoad && view && view.hidden) return;
    const t = document.documentElement.dataset.theme;
    const dark = t ? t === "dark" : window.matchMedia("(prefers-color-scheme: dark)").matches;
    $$("img[data-dark]").forEach((im) => {
      if (!im.dataset.light && im.getAttribute("src")) im.dataset.light = im.getAttribute("src");
      const next = dark ? im.dataset.dark : im.dataset.light;
      if (next && im.getAttribute("src") !== next) im.src = next;
    });
  }

  $$('input[name="rec_place"]').forEach((r) => r.addEventListener("change", () => {
    const isServer = r.value === "server" && r.checked;
    $("#server-fields").hidden = !isServer;
    $("#local-model-fields").hidden = isServer;
    syncLlmServerUi();
    renderServerModelBox();
    if (isServer && !foundServers.length) renderFound(savedAsFound());
  }));

  function shortModelLabel(label) {
    const s = String(label || "").trim();
    if (!s) return "";
    if (/cohere/i.test(s)) return "Cohere 2.0";
    if (/haas/i.test(s)) return "Haas";
    return s;
  }

  let localModels = [];
  let lastLocalSetup = null;
  let localSetupTimer = null;
  function renderLocalModels(models, setupState) {
    if (Array.isArray(models)) localModels = models;
    if (setupState !== undefined) lastLocalSetup = setupState;
    const findMeta = (id) => localModels.find((m) => m.id === id);
    const applyBadge = (elId, id) => {
      const el = $(elId);
      if (!el) return;
      const m = findMeta(id);
      el.classList.remove("ok-text", "err-text");
      if (!m) { el.textContent = ""; return; }
      if (m.ready) {
        el.textContent = "✓ このパソコンで使用可能";
        el.classList.add("ok-text");
      } else {
        el.textContent = "未導入（下のボタンから用意できます）";
      }
    };
    applyBadge("#local-model-st-haas", "haas-ja-v1.0");
    applyBadge("#local-model-st-cohere", "cohere-transcribe-2.0");

    const sel = ($('input[name="local_model"]:checked') || {}).value || "haas-ja-v1.0";
    const selMeta = findMeta(sel);
    const row = $("#local-model-setup-row");
    const btn = $("#btn-local-model-setup");
    const stEl = $("#local-model-setup-status");
    if (!row || !btn || !stEl) return;
    stEl.classList.remove("err-text", "ok-text");

    if (lastLocalSetup && lastLocalSetup.running) {
      row.hidden = false;
      btn.disabled = true;
      btn.textContent = "用意しています…";
      const pct = lastLocalSetup.total ? Math.min(100, Math.round((lastLocalSetup.done * 100) / lastLocalSetup.total)) : 0;
      stEl.textContent = `${lastLocalSetup.label || "準備中"} (${pct}%)`;
      return;
    }

    if (selMeta && !selMeta.ready) {
      row.hidden = false;
      btn.disabled = false;
      btn.textContent = `${selMeta.name} を用意する（${selMeta.size_label}）`;
      if (lastLocalSetup && lastLocalSetup.error && lastLocalSetup.model === sel) {
        stEl.textContent = `用意できませんでした: ${lastLocalSetup.error}`;
        stEl.classList.add("err-text");
      } else {
        stEl.textContent = "選ぶだけでは保存設定のみ変わります。ボタンを押すとこのパソコンにデータを用意します";
      }
    } else if (lastLocalSetup && lastLocalSetup.error && lastLocalSetup.model === sel) {
      row.hidden = false;
      btn.disabled = false;
      btn.textContent = "もう一度用意する";
      stEl.textContent = `用意できませんでした: ${lastLocalSetup.error}`;
      stEl.classList.add("err-text");
    } else {
      row.hidden = true;
    }
  }
  async function pollLocalSetup() {
    clearTimeout(localSetupTimer);
    try {
      const r = await api("/api/local/setup");
      const wasRunning = !!(lastLocalSetup && lastLocalSetup.running);
      renderLocalModels(r.local_models, r.setup);
      if (r.setup && r.setup.running) {
        localSetupTimer = setTimeout(pollLocalSetup, 600);
      } else if (wasRunning && r.setup && !r.setup.error) {
        toast(`✓ ${r.setup.label || "用意できました"}`);
        loadHeader();
      }
    } catch {}
  }
  $$('input[name="local_model"]').forEach((r) => r.addEventListener("change", () => {
    renderLocalModels(localModels, lastLocalSetup);
  }));
  $("#btn-local-model-setup").addEventListener("click", async () => {
    const sel = ($('input[name="local_model"]:checked') || {}).value || "haas-ja-v1.0";
    try {
      await api("/api/local/setup", { model: sel });
      pollLocalSetup();
    } catch (e) { toast(e.message, "err"); }
  });

  // ---- 辞書をほかのパソコンと合わせる ----
  function dictShareValue() {
    return ($('input[name="dict_share"]:checked') || {}).value || "";
  }
  function renderDictSync(info) {
    const st = (info && info.status) || {};
    const el = $("#dict-sync-status");
    if (dictShareValue() === "") {
      el.textContent = "";
    } else if (st.last_error) {
      el.textContent = `合わせられませんでした: ${st.last_error}`;
    } else if (st.last_ok) {
      const t = new Date(st.last_ok * 1000);
      el.textContent = `最後に合わせた時刻: ${t.toLocaleTimeString().slice(0, -3)}`;
    } else {
      el.textContent = "まだ合わせていません";
    }
    const box = $("#dict-folder-cands");
    box.innerHTML = "";
    ((info && info.folders) || []).forEach((f) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "btn";
      b.textContent = `${f.label} を使う`;
      b.title = f.path;
      b.addEventListener("click", () => {
        $("#set-dict-folder").value = f.path;
        $("#set-dict-folder").dispatchEvent(new Event("change", { bubbles: true }));
      });
      box.appendChild(b);
    });
    if (!box.children.length) {
      const s = document.createElement("span");
      s.className = "muted";
      s.textContent = "同期フォルダが見つかりませんでした。使っている同期フォルダの中のフォルダを書いてください";
      box.appendChild(s);
    }
    // 同期フォルダを選んだのに空なら、見つかったものを入れておく
    if (dictShareValue() === "folder" && !$("#set-dict-folder").value && info && info.folders && info.folders.length) {
      $("#set-dict-folder").value = info.folders[0].path;
    }
  }
  async function loadDictSync() {
    try { renderDictSync(await api("/api/dict-sync")); } catch {}
  }
  $$('input[name="dict_share"]').forEach((r) => r.addEventListener("change", () => {
    $("#dict-folder-fields").hidden = dictShareValue() !== "folder";
    loadDictSync();
  }));
  $("#btn-dict-sync").addEventListener("click", async () => {
    try {
      await saveSettings(true);
      const res = await api("/api/dict-sync/now", {});
      renderDictSync(res);
      toast(res.result === "off" ? "合わせる設定になっていません" : "辞書を合わせました");
      if (!$("#view-dict").hidden) loadDict();
    } catch (e) {
      toast(e.message, "err");
      loadDictSync();
    }
  });

  // 「別のパソコン」: サーバーを自動でさがして選ぶ
  function serverLines() {
    return $("#set-servers").value.split(/\r?\n/).map((x) => x.trim()).filter(Boolean);
  }
  let foundServers = [];
  let serverNames = {};
  let preferredServer = "";   // いつも使うサーバー
  const userNamed = new Set();   // 自分で名前を付けたサーバー（探し直しても上書きしない）
  const ipOf = (u) => String(u).replace(/^https?:\/\//, "").replace(/:\d+\/?$/, "");
  // まだ探していないときは、使っているサーバーを名前つきで出す
  let serverInfo = {};   // サーバーの URL → {name, version}（つながったときに分かったもの）
  function savedAsFound() {
    return serverLines().map((u) => ({
      url: u, name: serverNames[u] || (serverInfo[u] && serverInfo[u].name) || ipOf(u), via: "", ready: true, saved: true,
    }));
  }
  function renderFound(list) {
    foundServers = list;
    const box = $("#found-servers");
    box.innerHTML = "";
    const using = new Set(serverLines());
    for (const s of list) {
      const row = document.createElement("label");
      row.className = "found-item";
      const sInfo = findServerInfoByUrl(s.url);
      const kind = s.saved ? "" : s.ready ? (/(cuda|coreml|metal|gpu)/i.test(s.provider || "") ? " ・ GPU" : " ・ CPU") : " ・ 準備中（データを読み込み中）";
      const rawModel = s.model || (sInfo && sInfo.model) || "";
      const modelTag = s.ready && rawModel ? shortModelLabel(rawModel) : "";
      const aiTag = !s.saved && s.ready && s.ai_available ? " ・ AI 整形あり" : "";
      const speed = s.saved ? "" : ` ・ 返事 ${Number(s.ms) || 0}ms`;
      const shown = serverNames[s.url] || s.name;
      const checked = using.has(s.url);
      // 「いつも使う」を選んでいなければ、一覧のいちばん上を使う
      const firstUsed = serverLines()[0];
      const isPref = checked && (preferredServer ? preferredServer === s.url : firstUsed === s.url);
      const role = !checked ? "" : isPref ? '<span class="srv-role main">いつも使う</span>'
        : `<button type="button" class="srv-role sub" title="ふだんはこのパソコンを使います（予備は、いつも使うパソコンが止まっているときに使います）">いつもこれにする</button>`;
      const roleNote = !checked ? "" : isPref ? "" : "予備 ・ ";
      row.innerHTML = `<input type="checkbox" ${using.has(s.url) ? "checked" : ""}>
        <span class="srv-info"><input class="srv-name" maxlength="40" title="クリックで名前を変えられます">
        <small>${esc([roleNote.replace(/ ・ $/, ""), s.via, modelTag, kind.replace(/^ ・ /, ""), aiTag.replace(/^ ・ /, ""), speed.replace(/^ ・ /, ""), `${/^100\./.test(ipOf(s.url)) ? "Tailscale" : "家のネットワーク"} ${ipOf(s.url)}`].filter(Boolean).join(" ・ "))}</small></span>
        ${role}<span class="srv-edit" aria-hidden="true">✎</span>`;
      const roleBtn = row.querySelector("button.srv-role");
      if (roleBtn) roleBtn.addEventListener("click", (e) => {
        e.preventDefault();
        preferredServer = s.url;
        renderFound(foundServers);
        syncLlmServerUi();
        renderServerModelBox();
        autoSaveServers(`✓ いつも「${serverNames[s.url] || s.name}」を使います`);
      });
      const nameIn = row.querySelector(".srv-name");
      nameIn.value = shown;
      const commitName = () => {
        const v = nameIn.value.trim();
        if (!v) { nameIn.value = shown; return; }
        if (v === (serverNames[s.url] || s.name)) return;
        serverNames[s.url] = v;
        userNamed.add(s.url);
        syncLlmServerUi();
        autoSaveServers(`✓ 名前を「${v}」にしました`);
      };
      nameIn.addEventListener("click", (e) => e.preventDefault());   // 名前の欄を押してもチェックは変えない
      nameIn.addEventListener("blur", commitName);
      nameIn.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); nameIn.blur(); }
        if (e.key === "Escape") { nameIn.value = shown; nameIn.blur(); }
      });
      row.querySelector("input").addEventListener("change", (e) => {
        let lines = serverLines().filter((u) => u !== s.url);
        if (e.target.checked) {
          lines = [...lines, s.url];
          if (!serverNames[s.url] && s.name) serverNames[s.url] = s.name;
          if (!preferredServer) preferredServer = s.url;
        }
        $("#set-servers").value = lines.join("\n");
        if (!e.target.checked && preferredServer === s.url) preferredServer = "";
        renderFound(foundServers);
        syncLlmServerUi();
        renderServerModelBox();
        autoSaveServers("✓ 使うパソコンを変えました");
      });
      box.appendChild(row);
    }
  }
  let finding = false;
  async function findServers() {
    if (finding) return;
    finding = true;
    const st = $("#find-status");
    st.textContent = "さがしています…（数秒かかります）";
    $("#btn-find-servers").disabled = true;
    try {
      const r = await api("/api/find_servers", {});
      const list = r.servers || [];
      // 偽サーバーが自称 id 衝突で正規サーバーを隠せないよう、aliases の別 URL も候補として展開する
      const expanded = [];
      const seenFound = new Set();
      for (const s of list) {
        if (s.url && !seenFound.has(s.url)) {
          seenFound.add(s.url);
          expanded.push(s);
        }
        for (const aliasUrl of (s.aliases || [])) {
          if (aliasUrl && !seenFound.has(aliasUrl)) {
            seenFound.add(aliasUrl);
            expanded.push({
              ...s,
              url: aliasUrl,
              via: s.via || "別経路",
              aliases: [],
            });
          }
        }
      }
      // 見つかったサーバーを候補として表示するだけにし、ユーザーの確認（チェック）なしに自動登録・保存はしない
      const existing = serverLines();
      const using = new Set(existing);
      const displayList = [...expanded];
      const seenUrls = new Set(expanded.map((s) => s.url));
      for (const u of existing) {
        if (!seenUrls.has(u)) {
          displayList.push({
            url: u,
            name: serverNames[u] || (serverInfo[u] && serverInfo[u].name) || ipOf(u),
            via: "",
            ready: true,
            saved: true,
          });
        }
      }
      for (const s of expanded) {
        serverInfo[s.url] = {
          ...(serverInfo[s.url] || {}),
          name: s.name,
          provider: s.provider,
          engine: s.engine || "",
          model: s.model || "",
          model_id: s.model_id || "",
          version: s.version,
          ai_available: !!s.ai_available,
          ai_model: s.ai_model || "",
        };
      }
      renderFound(displayList);
      syncLlmServerUi();
      renderServerModelBox();
      const readyList = expanded.filter((s) => s.ready);
      const newReady = readyList.filter((s) => !using.has(s.url));
      if (!list.length) {
        st.textContent = "見つかりませんでした。相手のパソコンの準備がまだなら、下の「準備のしかた」を見てください";
        $("#server-guide").open = true;
      } else if (!readyList.length) {
        st.textContent = "見つかりましたが、まだ準備中です（データを読み込み中）。少し待ってから、もう一度さがしてください";
      } else if (newReady.length) {
        st.textContent = `${readyList.length} 台見つかりました。使うパソコンにチェックを入れてください（確認なしで自動追加はしません）`;
      } else {
        st.textContent = "登録済みのパソコンが見つかりました";
      }
    } catch (e) {
      st.textContent = "さがせませんでした: " + e.message;
    } finally {
      finding = false;
      $("#btn-find-servers").disabled = false;
    }
  }
  $("#btn-find-servers").addEventListener("click", findServers);
  // 使うサーバーの変更は、その場で保存する（「設定を保存」を押さなくてよい）
  async function autoSaveServers(msg) {
    try {
      await saveSettings(true);
      syncLlmServerUi();
      if (msg) toast(msg);
      setTimeout(loadHeader, 600);
    } catch (e) {
      toast(e.message, "err");
    }
  }
  // 「アドレスを自分で書く」欄を直したら、上のチェックも合わせる
  $("#set-servers").addEventListener("input", () => {
    const searched = foundServers.filter((s) => !s.saved);
    renderFound(searched.length ? searched : savedAsFound());
    syncLlmServerUi();
    renderServerModelBox();
  });

  let serverModelSwitching = false;
  function serverModelDesc(id) {
    if (id === "cohere-transcribe-2.0") {
      return "高精度・14言語・フィラー除去内蔵（辞書ブースト非対応）";
    }
    return "日本語特化・超高速・辞書ブースト対応";
  }
  function renderServerModelBox() {
    const box = $("#server-model-box");
    const choices = $("#server-model-choices");
    const statusEl = $("#server-model-status");
    const labelEl = $("#server-model-label");
    if (!box || !choices || !statusEl || !labelEl) return;
    const meta = primaryServerMeta();
    const models = meta.info && Array.isArray(meta.info.available_models) ? meta.info.available_models : [];
    if (meta.place !== "server" || !meta.target || !models.length) {
      box.hidden = true;
      return;
    }
    box.hidden = false;
    labelEl.textContent = `${meta.name} で使う音声認識モデル`;
    choices.innerHTML = "";
    const curId = meta.info.model_id || (meta.info.engine === "cohere" ? "cohere-transcribe-2.0" : "haas-ja-v1.0");
    for (const m of models) {
      const opt = document.createElement("label");
      opt.className = "place-opt" + (m.ready ? "" : " disabled");
      const active = curId === m.id;
      const stateText = !m.ready
        ? "未導入（サーバー側で用意が必要です）"
        : active
          ? "使用中"
          : "切り替え可能";
      opt.innerHTML = `<input type="radio" name="server_model_choice" value="${esc(m.id)}" ${active ? "checked" : ""} ${m.ready && !serverModelSwitching ? "" : "disabled"}>
        <span><b>${esc(m.name)}</b><small>${esc(serverModelDesc(m.id))}</small><small class="model-status ${m.ready && active ? "ok-text" : ""}">${esc(stateText)}</small></span>`;
      const radio = opt.querySelector("input");
      radio.addEventListener("change", async () => {
        if (!radio.checked || serverModelSwitching || !m.ready) return;
        serverModelSwitching = true;
        statusEl.classList.remove("err-text", "ok-text");
        statusEl.textContent = `${m.name} に切り替えています…`;
        renderServerModelBox();
        try {
          const r = await api("/api/server/model", { url: meta.target, model: m.id });
          if (r.server_info) serverInfo = { ...r.server_info };
          statusEl.classList.add("ok-text");
          statusEl.textContent = `✓ ${m.name} に切り替えました`;
          toast(`✓ サーバーのモデルを ${m.name} に切り替えました`);
        } catch (e) {
          statusEl.classList.add("err-text");
          statusEl.textContent = `切り替えられませんでした: ${e.message}`;
          toast(e.message, "err");
        } finally {
          serverModelSwitching = false;
          renderFound(foundServers.length ? foundServers : savedAsFound());
          renderServerModelBox();
          loadHeader();
        }
      });
      choices.appendChild(opt);
    }
    if (!serverModelSwitching && !statusEl.textContent) {
      statusEl.textContent = "サーバーに入っているモデルをその場で切り替えられます";
    }
  }

  // 設定: 左の項目を押すと、その項目だけを出す（最後に見た項目を覚えておく）
  function showSettingsSection(sec) {
    if (!$(`.set-nav button[data-sec="${sec}"]`)) sec = "basic";
    $$(".set-nav button").forEach((b) => b.setAttribute("aria-current", String(b.dataset.sec === sec)));
    $$("#view-settings .setting-card").forEach((c) => { c.hidden = c.dataset.sec !== sec; });
    try { localStorage.setItem("onseiman.settingsSection", sec); } catch {}
    if (sec === "ai") syncLlmServerUi();
  }
  $$(".set-nav button").forEach((b) => b.addEventListener("click", () => showSettingsSection(b.dataset.sec)));
  (() => {
    let sec = "basic";
    try { sec = localStorage.getItem("onseiman.settingsSection") || "basic"; } catch {}
    showSettingsSection(sec);
  })();

  function openUpdateSection() {
    switchTab("settings");
    showSettingsSection("update");
    const card = $("#ver-card");
    if (card) {
      setTimeout(() => {
        card.scrollIntoView({ behavior: "smooth", block: "center" });
        card.classList.remove("flash");
        void card.offsetWidth;
        card.classList.add("flash");
      }, 50);
    }
  }

  // トレイのメニューから押されて、窓が前に出たとき: 頼まれたタブに切り替える
  async function checkUiRequest() {
    try {
      const r = await api("/api/ui-request");
      if (r.tab === "update") {
        openUpdateSection();
        loadHeader();
      } else if (r.tab) {
        switchTab(r.tab);
      }
    } catch {}
  }
  window.addEventListener("focus", checkUiRequest);
  document.addEventListener("visibilitychange", () => { if (!document.hidden) checkUiRequest(); });

  // ---- 新しい版のお知らせ・更新進行表示 ----
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const verTag = (v) => (String(v || "").startsWith("v") ? String(v) : `v${v}`);
  let updateInProgress = false;
  let pollFailCount = 0;

  function markPollOk() {
    pollFailCount = 0;
    const disc = $("#disconnected-banner");
    if (disc) disc.hidden = true;
  }

  function markPollFail() {
    if (updateInProgress) return;
    pollFailCount += 1;
    if (pollFailCount >= 2) {
      const disc = $("#disconnected-banner");
      if (disc) disc.hidden = false;
    }
  }

  $("#btn-disc-close").addEventListener("click", () => {
    try { window.close(); } catch {}
    toast("自動で閉じない場合は、右上の × でこの画面を閉じてください");
  });

  function renderJustUpdated(prev, cur) {
    const box = $("#updated-done-banner");
    if (!box) return;
    if (prev) {
      box.hidden = false;
      $("#udb-title").textContent = `OnseiMan を ${verTag(prev)} → ${verTag(cur)} に更新しました`;
    } else {
      box.hidden = true;
    }
  }

  $("#btn-updated-done-ok").addEventListener("click", () => {
    $("#updated-done-banner").hidden = true;
    api("/api/update/ack", {}).catch(() => {});
  });

  function setUpdateStep(stepNum, stepState) {
    const el = $(`#upd-step-${stepNum}`);
    if (el) el.className = `upd-step ${stepState}`;
  }

  function resetUpdateButtons() {
    $("#btn-update-run").disabled = false;
    $("#btn-ver-run").disabled = false;
    $("#btn-ver-check").disabled = false;
  }

  function renderUpdate(u) {
    const box = $("#update-banner");
    let later = "";
    try { later = sessionStorage.getItem("onseiman.updateLater") || ""; } catch {}
    if (!u || later === u.version) { box.hidden = true; return; }
    box.hidden = false;
    $("#ub-title").textContent = `新しい版があります（${u.current} → ${u.version}）`;
    $("#ub-notes").textContent = u.notes || "";
    $("#ub-notes-box").hidden = !u.notes;
    $("#ub-dev").hidden = !u.dev;
    $("#btn-update-run").hidden = !u.can_run;
    box.dataset.version = u.version;
  }
  $("#btn-update-later").addEventListener("click", () => {
    try { sessionStorage.setItem("onseiman.updateLater", $("#update-banner").dataset.version || ""); } catch {}
    $("#update-banner").hidden = true;
  });

  // 「今すぐ更新」（お知らせの帯と、設定の「新しい版にする」の両方から）
  async function runUpdate(v) {
    const targetVer = v || $("#ver-current").textContent || "";
    const ok = await askConfirm(
      `${verTag(targetVer)} に更新します`,
      "更新の流れ：\n"
        + "1. 新しい版をダウンロードして安全確認します\n"
        + "2. OnseiMan を自動で入れ替えて起動し直します\n"
        + "3. 新しい OnseiMan の画面が自動で開きます\n\n"
        + "設定・辞書・履歴はそのまま残り、前の版は backup フォルダに保管されます。",
      "更新を始める", "やめる");
    if (!ok) return;

    updateInProgress = true;
    $("#disconnected-banner").hidden = true;
    $("#btn-update-run").disabled = true;
    $("#btn-ver-run").disabled = true;
    $("#btn-ver-check").disabled = true;

    const ov = $("#update-overlay");
    ov.hidden = false;
    $("#upd-ov-title").textContent = `${verTag(targetVer)} に更新しています`;
    $("#upd-ov-sub").textContent = "そのまま少しお待ちください。完了すると新しい OnseiMan の画面が自動で開きます。";
    $("#upd-ov-err").hidden = true;
    $("#upd-ov-err").textContent = "";
    $("#upd-ov-actions").hidden = true;
    setUpdateStep(1, "active");
    setUpdateStep(2, "pending");
    setUpdateStep(3, "pending");
    $("#ver-status").textContent = "更新ファイルをダウンロードして確認しています…";

    async function waitForRestartAndFinish(doneVer) {
      setUpdateStep(1, "done");
      setUpdateStep(2, "active");
      setUpdateStep(3, "pending");
      $("#upd-ov-sub").textContent = "OnseiMan を入れ替えて起動し直しています（数秒お待ちください）";
      $("#ver-status").textContent = "入れ替えて起動し直しています…";

      let restarted = false;
      for (let i = 0; i < 25; i++) {
        await sleep(600);
        const ctrl = new AbortController();
        const tid = setTimeout(() => ctrl.abort(), 1200);
        try {
          const r = await fetch("/api/state?header_only=1", { credentials: "same-origin", signal: ctrl.signal });
          clearTimeout(tid);
          if (!r.ok) { restarted = true; break; }
          const st = await r.json().catch(() => null);
          if (st && st.version && pageVersion && st.version !== pageVersion) {
            restarted = true;
            break;
          }
        } catch {
          clearTimeout(tid);
          restarted = true;
          break;
        }
      }

      if (!restarted) {
        $("#upd-ov-title").textContent = "再起動の確認がタイムアウトしました";
        $("#upd-ov-err").textContent = "自動で開き直らない場合は、OnseiMan を起動し直してください。";
        $("#upd-ov-err").hidden = false;
        $("#btn-upd-ov-close").textContent = "閉じる";
        $("#upd-ov-actions").hidden = false;
        $("#btn-upd-ov-close").onclick = () => {
          ov.hidden = true;
          updateInProgress = false;
          resetUpdateButtons();
        };
        return;
      }

      setUpdateStep(2, "done");
      setUpdateStep(3, "active");
      $("#upd-ov-sub").textContent = "新しい OnseiMan を起動しています。まもなく新しい画面が自動で開きます…";
      await sleep(3500);

      setUpdateStep(3, "done");
      $("#upd-ov-title").textContent = `${verTag(doneVer)} への更新が完了しました`;
      $("#upd-ov-sub").textContent = "新しく開いた OnseiMan の画面をお使いください。この古い画面は閉じて大丈夫です。";
      $("#btn-upd-ov-close").textContent = "この画面を閉じる";
      $("#upd-ov-actions").hidden = false;
      $("#btn-upd-ov-close").onclick = () => {
        try { window.close(); } catch {}
        ov.hidden = true;
        $("#disconnected-banner").hidden = false;
        toast("ブラウザの制限で閉じない場合は、右上の × でこの画面を閉じてください");
      };
      try { window.close(); } catch {}
    }

    try {
      const res = await api("/api/update/run", {});
      await waitForRestartAndFinish(res.version || targetVer);
    } catch (e) {
      if (e instanceof TypeError) {
        await waitForRestartAndFinish(targetVer);
        return;
      }
      const msg = (e && e.message) ? e.message : "更新に失敗しました";
      $("#upd-ov-title").textContent = "更新できませんでした";
      $("#upd-ov-sub").textContent = "前の版のまま動き続けています。通信状況を確認して、もう一度お試しください。";
      $("#upd-ov-err").textContent = msg;
      $("#upd-ov-err").hidden = false;
      $("#ver-status").textContent = `更新できませんでした: ${msg}`;
      $("#btn-upd-ov-close").textContent = "閉じる";
      $("#upd-ov-actions").hidden = false;
      $("#btn-upd-ov-close").onclick = () => {
        ov.hidden = true;
        updateInProgress = false;
        resetUpdateButtons();
      };
    }
  }
  $("#btn-update-run").addEventListener("click", () => runUpdate($("#update-banner").dataset.version || ""));

  // 設定の「新しい版にする」
  function renderVersionCard(st, checkedNow = false) {
    $("#ver-current").textContent = st.version || "-";
    const u = st.update;
    $("#btn-ver-run").hidden = !(u && u.can_run);
    $("#ver-dev").hidden = !(u && u.dev);
    $("#ver-notes-box").hidden = !(u && u.notes);
    $("#ver-notes").textContent = (u && u.notes) || "";
    if (u) {
      $("#ver-status").textContent = `新しい版があります: ${u.version}`;
      $("#btn-ver-run").dataset.version = u.version;
      $("#btn-ver-run").textContent = `今すぐ ${u.version} に更新`;
    } else if (checkedNow) {
      $("#ver-status").textContent = "✓ 最新版です";
    }
  }
  $("#btn-ver-check").addEventListener("click", async () => {
    const btn = $("#btn-ver-check");
    btn.disabled = true;
    $("#ver-status").textContent = "確かめています…";
    try {
      const r = await api("/api/update/check", {});
      renderVersionCard({ version: $("#ver-current").textContent, update: r.update }, true);
      if (r.update) renderUpdate(r.update);
    } catch (e) {
      $("#ver-status").textContent = "確かめられませんでした（インターネットにつながっているか確かめてください）";
    } finally {
      btn.disabled = false;
    }
  });
  $("#btn-ver-run").addEventListener("click", () => runUpdate($("#btn-ver-run").dataset.version || ""));
  // 右上の版のボタン → 設定の「新しい版にする」へ
  $("#ver-btn").addEventListener("click", openUpdateSection);

  // ---- 認識役のパソコンが古い版のとき ----
  function renderServerOutdated(list) {
    const box = $("#server-old-banner");
    const key = (list || []).map((s) => `${s.url}@${s.version}`).join(",");
    let later = "";
    try { later = sessionStorage.getItem("onseiman.serverOldLater") || ""; } catch {}
    if (!list || !list.length || later === key) { box.hidden = true; return; }
    box.hidden = false;
    box.dataset.key = key;
    const names = list.map((s) => `${s.name}（${s.version}）`).join("、");
    $("#sob-title").textContent = `認識役のパソコンが古い版です: ${names}`;
  }
  $("#btn-server-old-later").addEventListener("click", () => {
    try { sessionStorage.setItem("onseiman.serverOldLater", $("#server-old-banner").dataset.key || ""); } catch {}
    $("#server-old-banner").hidden = true;
  });

  // ---- マイクテスト（設定の「マイク」の「試す」） ----
  let micTimer = null;
  function renderMicTest(t) {
    const box = $("#mic-test");
    box.hidden = !t || t.state === "idle";
    if (box.hidden) return;
    const st = { recording: `話してください…（あと ${Math.ceil(t.left || 0)} 秒）`, recognizing: "文字にしています…", done: "結果", error: "うまくいきませんでした" };
    $("#mt-state").textContent = st[t.state] || "";
    $("#mt-level").style.width = `${Math.round((t.state === "recording" ? t.level || 0 : 0) * 100)}%`;
    $("#mt-level").parentElement.hidden = t.state !== "recording";
    const v = $("#mt-verdict");
    v.textContent = t.verdict || "";
    v.className = `mt-verdict ${t.verdict_kind || ""}`;
    $("#mt-text").textContent = t.state === "done"
      ? (t.text ? `聞き取った文: ${t.text}${t.backend ? `（${t.backend}）` : ""}` : (t.verdict_kind === "ng" ? "" : `聞き取れる言葉がありませんでした${t.backend ? `（${t.backend}）` : ""}`))
      : "";
    $("#btn-mic-test").disabled = t.state === "recording" || t.state === "recognizing";
  }
  async function pollMicTest() {
    clearTimeout(micTimer);
    try {
      const t = await api("/api/mic_test");
      renderMicTest(t);
      if (t.state === "recording" || t.state === "recognizing") micTimer = setTimeout(pollMicTest, 150);
    } catch { /* 古い版 */ }
  }
  $("#btn-mic-test").addEventListener("click", async () => {
    try {
      await api("/api/mic_test/start", {});
      pollMicTest();
    } catch (e) { toast(e.message, "err"); }
  });

  // ---- Navigation ----
  function switchTab(tab) {
    $$("nav .seg-btn").forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.tab === tab)));
    $$(".view").forEach((v) => { v.hidden = v.id !== `view-${tab}`; });
    if (tab === "dict") loadDict();
    if (tab === "settings") loadSettings();
    if (tab === "help") {
      applyHelpImages(true);
      loadHeader();
    }
    if (tab === "history") {
      if (historyDirty) { historyDirty = false; renderHistory(); }
      loadState();
    }
    if (tab === "candidates") {
      if (candidatesDirty) { candidatesDirty = false; renderCandidates(); }
      loadState();
    }
    history.replaceState(null, "", `#${tab}`);
  }
  $$("nav .seg-btn").forEach((b) => b.addEventListener("click", () => switchTab(b.dataset.tab)));

  // ---- State / History / Candidates ----
  // 上の表示（接続・録音キー・候補の数・お知らせ）
  // この画面を読み込んだときの OnseiMan の版。起動し直して版が変わっていたら、画面を読み直す
  // （開きっぱなしの古い画面のままだと、新しい版の仕組みとかみ合わずにボタンが空振りする）
  let pageVersion = "";
  let pollInFlightCount = 0;
  let lastHistoryRev = null;
  let lastCandidatesRev = null;
  let historyDirty = false;
  let candidatesDirty = false;
  let lastStatsKey = "";

  function reloadIfVersionChanged(v) {
    if (!v) return;
    if (!pageVersion) { pageVersion = v; return; }
    if (v !== pageVersion) location.reload();
  }
  function syncThemeFromState(st) {
    if (!themeLoadedFromServer && (st.ui_theme === "dark" || st.ui_theme === "light")) {
      themeLoadedFromServer = true;
      document.documentElement.dataset.theme = st.ui_theme;
      try { localStorage.setItem("onseiman.theme", st.ui_theme); } catch {}
      applyHelpImages();
    }
  }
  function renderHeader(st) {
    reloadIfVersionChanged(st.version);
    const isLan = String(st.backend || "").startsWith("LAN");
    const isLoc = String(st.backend || "").startsWith("Local");
    const mTag = st.active_model && (isLan || isLoc) ? `（${shortModelLabel(st.active_model)}）` : "";
    $("#hdr-backend").textContent = st.server_name && isLan
      ? `${st.server_name} で認識${mTag}` : `${friendlyStatus(st.backend)}${mTag}`;
    $("#conn").title = st.backend ? `くわしく: ${st.backend}` : "";
    $("#conn").dataset.state = isLan ? "ok" : "local";
    $("#hdr-hotkey").textContent = friendlyKey(st.hotkey || "ralt") + (st.hotkey_extra ? ` / ${friendlyKey(st.hotkey_extra)}` : "");
    $$(".help-hk").forEach((k) => { k.textContent = friendlyKey(st.hotkey || "ralt"); });
    const cc = $("#cand-count");
    const candCount = typeof st.candidates_count === "number" ? st.candidates_count : (st.candidates || []).length;
    cc.textContent = String(candCount);
    cc.classList.toggle("has-items", candCount > 0);
    renderJustUpdated(st.just_updated_from, st.version);
    renderUpdate(st.update);
    renderServerOutdated(st.server_outdated);
    renderVersionCard(st);
    // 右上の版のボタン: 新しい版があれば色を変えて知らせる
    const pill = $("#ver-btn");
    pill.classList.toggle("has-update", !!st.update);
    $("#ver-pill-text").textContent = st.update ? `${st.version} → ${st.update.version}` : (st.version || "-");
    pill.title = st.update ? "新しい版があります。押すと「新しい版にする」を開きます" : "押すと「新しい版にする」を開きます（更新を確認できます）";
  }
  async function loadHeader() {
    pollInFlightCount++;
    try {
      const st = await api("/api/state?header_only=1");
      syncThemeFromState(st);
      if (lastHistoryRev !== null && typeof st.history_rev === "number" && st.history_rev !== lastHistoryRev) {
        historyDirty = true;
      }
      if (lastCandidatesRev !== null && typeof st.candidates_rev === "number" && st.candidates_rev !== lastCandidatesRev) {
        candidatesDirty = true;
      }
      renderHeader(st);
      markPollOk();
    } catch (e) {
      markPollFail();
      console.error(e);
    } finally {
      pollInFlightCount = Math.max(0, pollInFlightCount - 1);
    }
  }
  // 3 秒ごとに取りに行くが、サーバー側のリビジョンが変わっていなければ再描画・配列転送を行わない
  async function loadState(force = false) {
    pollInFlightCount++;
    try {
      const qs = (!force && lastHistoryRev !== null && lastCandidatesRev !== null)
        ? `?since_history=${lastHistoryRev}&since_candidates=${lastCandidatesRev}`
        : "";
      const next = await api(`/api/state${qs}`);
      syncThemeFromState(next);
      const prevHist = state.history || [];
      const prevCands = state.candidates || [];
      const prevDism = state.dismissed || [];
      state = next;
      if (next.history_unchanged) {
        state.history = prevHist;
      } else {
        lastHistoryRev = typeof next.history_rev === "number" ? next.history_rev : null;
        historyDirty = true;
      }
      if (next.candidates_unchanged) {
        state.candidates = prevCands;
        state.dismissed = prevDism;
      } else {
        lastCandidatesRev = typeof next.candidates_rev === "number" ? next.candidates_rev : null;
        candidatesDirty = true;
      }
      if (force) {
        historyDirty = true;
        candidatesDirty = true;
      }
      renderHeader(state);
      markPollOk();
      renderStats(state.stats || {});
      const revBtn = $("#btn-revert-ai");
      if (revBtn) {
        revBtn.hidden = !state.can_revert_ai;
        if (state.last_ai_preview) {
          revBtn.title = `直前の AI 整形を原文「${state.last_ai_preview}」に戻します（音声で「そのままに戻して」でも可）`;
        }
      }
      if (historyDirty && !$("#view-history").hidden) {
        historyDirty = false;
        renderHistory();
      }
      if (candidatesDirty && !$("#view-candidates").hidden) {
        candidatesDirty = false;
        renderCandidates();
      }
    } catch (e) {
      markPollFail();
      console.error(e);
    } finally {
      pollInFlightCount = Math.max(0, pollInFlightCount - 1);
    }
  }

  // 「LAN (cpu)」「LAN-cpu+AI」などを、使う人に分かる言葉に
  function friendlyStatus(s) {
    s = s || "";
    if (s.startsWith("LAN")) return "サーバーで認識";
    if (s.startsWith("Local")) return "このパソコンで認識";
    if (s === "未接続") return "つながっていません";
    return s || "準備中";
  }
  function friendlyBackend(b) {
    b = b || "";
    let label = b.startsWith("LAN") ? "サーバー" : b.startsWith("Local") ? "このPC" : b.split(/[+×]/)[0];
    if (b.includes("整えずに")) label += "（AI を待たずに入力）";
    else if (b.includes("+AI")) label += "＋AI整形";
    else if (b.includes("整理")) label += "＋言い直し整理";
    return label;
  }
  function secs(ms) {
    return `${(Number(ms || 0) / 1000).toFixed(1)}秒`;
  }

  function renderStats(s) {
    const row = $("#stats-row");
    const count = s && s.count ? Number(s.count) : 0;
    const key = count
      ? `${count}|${s.chars}|${s.saved_min}|${s.chars_per_min}|${s.active_days}|${s.streak}`
      : "0";
    if (key === lastStatsKey) return;
    lastStatsKey = key;
    if (!count) { row.hidden = true; row.innerHTML = ""; return; }
    row.hidden = false;
    const n = (v) => Number(v || 0).toLocaleString("ja-JP");
    const saved = s.saved_min >= 60 ? `${Math.floor(s.saved_min / 60)}<small>時間</small>${s.saved_min % 60}<small>分</small>` : `${n(s.saved_min)}<small>分</small>`;
    const tiles = [
      [`${n(s.chars)}<small>文字</small>`, "声で入力した文字数"],
      [saved, "節約できた時間（キーボードで打つのと比べて）"],
      [`${n(s.chars_per_min)}<small>文字/分</small>`, "話す速さ"],
      [`${n(s.active_days)}<small>日</small>`, `使った日数（いま ${n(s.streak)} 日連続）`],
    ];
    row.innerHTML = tiles.map(([v, l]) => `<div class="stat"><div class="stat-v">${v}</div><div class="stat-l">${esc(l)}</div></div>`).join("");
  }

  function bindDebouncedSearch(el, fn, ms = 120) {
    if (!el) return;
    let tid = null;
    const run = () => { clearTimeout(tid); tid = setTimeout(fn, ms); };
    el.addEventListener("input", (e) => { if (!e.isComposing) run(); });
    el.addEventListener("compositionend", () => { clearTimeout(tid); fn(); });
  }

  function renderHistory() {
    const q = ($("#hist-search").value || "").trim().toLowerCase();
    const list = $("#hist-list");
    const entries = state.history || [];
    const filtered = entries.map((h, i) => ({ ...h, _idx: i }))
      .filter((h) => !q || h.text.toLowerCase().includes(q) || h.raw_text.toLowerCase().includes(q));
    if (selectedIdx >= entries.length) selectedIdx = -1;
    if (!filtered.length) {
      list.innerHTML = '<div class="empty">認識履歴はまだありません</div>';
      syncPlayButtons();
      return;
    }
    const frag = document.createDocumentFragment();
    for (const h of filtered) {
      const div = document.createElement("div");
      div.className = "hist-item" + (h._idx === selectedIdx ? " selected" : "");
      div.dataset.idx = String(h._idx);
      div.innerHTML = `
        <div class="hist-meta">
          ${h.has_audio ? `<button type="button" class="play-btn" data-audio="${esc(h.audio)}" title="録音を聞く">▶</button>` : ""}
          <span>${esc(h.timestamp)}</span>
          ${h.failed ? "" : `<span class="tag" title="${esc(h.backend)}">${esc(friendlyBackend(h.backend))} · ${secs(h.elapsed_ms)}</span>`}
        </div>
        ${h.failed
          ? `<div class="hist-failed"><span>${esc(h.failed)}</span>${h.has_audio ? '<button type="button" class="btn sm retry-btn">再試行</button>' : ""}</div>`
          : `<div class="hist-text">${esc(h.text)}</div>`}`;
      frag.appendChild(div);
    }
    list.replaceChildren(frag);
    if (selectedIdx === -1 && filtered.length) selectHistory(filtered[0]._idx);
    syncPlayButtons();
  }
  $("#hist-list").addEventListener("click", (ev) => {
    const pb = ev.target.closest(".play-btn");
    if (pb) { ev.stopPropagation(); togglePlay(pb.dataset.audio || ""); return; }
    const rb = ev.target.closest(".retry-btn");
    if (rb) {
      ev.stopPropagation();
      const item = rb.closest(".hist-item");
      const idx = item ? Number(item.dataset.idx) : -1;
      if (idx >= 0) retryEntry(state.history[idx]);
      return;
    }
    const item = ev.target.closest(".hist-item");
    if (item && item.dataset.idx != null) selectHistory(Number(item.dataset.idx));
  });
  $("#hist-list").addEventListener("dblclick", (ev) => {
    if (ev.target.closest(".play-btn, .retry-btn")) { ev.stopPropagation(); return; }
    const item = ev.target.closest(".hist-item");
    if (item && item.dataset.idx != null) { selectHistory(Number(item.dataset.idx)); copyCurrent(); }
  });

  // ---- 録音を聞く（録音は音が小さいので、聞きやすい大きさに上げて再生する） ----
  let player = null;   // { name, ctx, src }
  function stopPlay() {
    if (!player) return;
    try { player.src.onended = null; player.src.stop(); player.ctx.close(); } catch {}
    player = null;
    syncPlayButtons();
  }
  async function togglePlay(name) {
    if (!name) return;
    if (player && player.name === name) return stopPlay();
    stopPlay();
    try {
      const res = await fetch(`/api/audio/${encodeURIComponent(name)}`);
      if (!res.ok) throw new Error("録音が残っていません");
      const ctx = new (window.AudioContext || window.webkitAudioContext)();
      const buf = await ctx.decodeAudioData(await res.arrayBuffer());
      let peak = 0;
      for (let c = 0; c < buf.numberOfChannels; c++) {
        const d = buf.getChannelData(c);
        for (let i = 0; i < d.length; i += 4) { const v = Math.abs(d[i]); if (v > peak) peak = v; }
      }
      const gain = ctx.createGain();
      gain.gain.value = peak > 0.001 ? Math.min(30, 0.85 / peak) : 1;
      const src = ctx.createBufferSource();
      src.buffer = buf;
      src.connect(gain).connect(ctx.destination);
      src.onended = () => { if (player && player.name === name) stopPlay(); };
      src.start();
      player = { name, ctx, src };
      syncPlayButtons();
    } catch (e) {
      toast(e.message || "再生できませんでした", "err");
    }
  }
  function syncPlayButtons() {
    const now = player ? player.name : "";
    $$(".play-btn").forEach((b) => {
      const on = b.dataset.audio === now;
      b.textContent = on ? "■" : "▶";
      b.classList.toggle("playing", on);
    });
    const sel = state.history[selectedIdx];
    const btn = $("#btn-play-sel");
    if (btn) {
      btn.disabled = !(sel && sel.has_audio);
      btn.textContent = sel && sel.audio === now && now ? "■ 止める" : "▶ 録音を聞く";
    }
  }

  function selectHistory(idx) {
    selectedIdx = idx;
    const h = state.history[idx];
    if (!h) return;
    $("#detail-meta").textContent = h.failed ? h.timestamp : `${h.timestamp} · ${friendlyBackend(h.backend)}（${secs(h.elapsed_ms)}）`;
    $("#detail-raw").value = h.raw_text || h.text;
    $("#detail-final").value = h.text;
    $("#btn-retry-sel").disabled = !h.has_audio;
    syncPlayButtons();
    const list = $("#hist-list");
    list.querySelector(".hist-item.selected")?.classList.remove("selected");
    list.querySelector(`.hist-item[data-idx="${idx}"]`)?.classList.add("selected");
  }

  async function retryEntry(h) {
    if (!h || !h.has_audio) return toast("この履歴の音声は残っていません", "err");
    await api("/api/retry", { timestamp: h.timestamp, audio: h.audio });
    toast("もう一度文字にしています…（できたらコピーします）");
    setTimeout(loadState, 1500);
    setTimeout(loadState, 4000);
  }

  async function copyCurrent() {
    const txt = $("#detail-final").value;
    if (!txt) return;
    await api("/api/copy", { text: txt });
    toast("クリップボードにコピーしました");
  }

  bindDebouncedSearch($("#hist-search"), renderHistory, 120);
  $("#btn-refresh").addEventListener("click", () => loadState(true).then(() => toast("更新しました")));
  $("#btn-revert-ai").addEventListener("click", async () => {
    try {
      await api("/api/revert_last_ai", {});
      toast("直前の AI 整形を原文に差し戻しました");
      loadState();
    } catch (e) { toast(e.message, "err"); }
  });
  $("#btn-cand-refresh").addEventListener("click", () => loadState(true).then(() => toast("更新しました")));

  // ---- AI 語彙提案（履歴分析） ----
  let vocabSuggestions = [];
  function renderVocabSuggestions() {
    const box = $("#vocab-suggest-box");
    const list = $("#vocab-suggest-list");
    list.innerHTML = "";
    if (!vocabSuggestions.length) {
      box.hidden = true;
      return;
    }
    box.hidden = false;
    vocabSuggestions.forEach((it, idx) => {
      const row = document.createElement("label");
      row.className = "found-item";
      row.style.alignItems = "flex-start";
      const readings = (it.readings || []).join(" / ");
      const heard = (it.heard || []).join(" / ");
      const metaParts = [];
      if (readings) metaParts.push(`読み: ${readings}`);
      if (heard) metaParts.push(`誤認識例: ${heard}`);
      if (it.replaces) metaParts.push(`置換元: ${it.replaces}`);
      if (it.reason) metaParts.push(it.reason);
      row.innerHTML = `<input type="checkbox" data-vidx="${idx}" checked style="margin-top:3px">
        <span class="srv-info"><strong>${esc(it.written)}</strong>
        <small>${esc(metaParts.join(" ・ "))}</small></span>`;
      list.appendChild(row);
    });
  }
  $("#btn-vocab-suggest").addEventListener("click", async () => {
    const btn = $("#btn-vocab-suggest");
    const st = $("#vocab-suggest-status");
    const limit = parseInt($("#vocab-suggest-limit").value || "50", 10);
    btn.disabled = true;
    st.textContent = "履歴を AI で分析しています…（数秒〜数十秒かかります）";
    try {
      const r = await api("/api/suggest_vocabulary", { limit });
      vocabSuggestions = r.suggestions || [];
      renderVocabSuggestions();
      if (vocabSuggestions.length) {
        st.textContent = `${vocabSuggestions.length} 件の語彙候補が見つかりました。追加したいものにチェックを入れてください。`;
      } else {
        st.textContent = r.message || "新しく追加すべき語彙候補は見つかりませんでした。";
      }
    } catch (e) {
      st.textContent = e.message;
      toast(e.message, "err");
    } finally {
      btn.disabled = false;
    }
  });
  $("#btn-vocab-clear").addEventListener("click", () => {
    vocabSuggestions = [];
    renderVocabSuggestions();
  });
  $("#btn-vocab-apply").addEventListener("click", async () => {
    const picked = $$('#vocab-suggest-list input[type="checkbox"]:checked')
      .map((cb) => vocabSuggestions[Number(cb.dataset.vidx)])
      .filter(Boolean);
    if (!picked.length) return toast("追加する語彙を選んでください", "err");
    const btn = $("#btn-vocab-apply");
    btn.disabled = true;
    try {
      const r = await api("/api/suggest_vocabulary/apply", { items: picked });
      toast(`${r.applied || picked.length} 件の語彙を辞書に追加しました`);
      vocabSuggestions = [];
      renderVocabSuggestions();
      $("#vocab-suggest-status").textContent = "辞書へ反映しました。次回の録音から有効になります。";
      loadDict().catch(() => {});
    } catch (e) {
      toast(e.message, "err");
    } finally {
      btn.disabled = false;
    }
  });
  $("#btn-copy").addEventListener("click", copyCurrent);
  $("#btn-play-sel").addEventListener("click", () => { const h = state.history[selectedIdx]; if (h) togglePlay(h.audio); });
  $("#btn-retry-sel").addEventListener("click", () => retryEntry(state.history[selectedIdx]));

  // Quick dictionary modal
  const qm = $("#quick-modal");
  $("#btn-quick-dict").addEventListener("click", () => {
    const rawEl = $("#detail-raw");
    const sel = rawEl.value.substring(rawEl.selectionStart, rawEl.selectionEnd).trim();
    $("#qm-src").value = sel || rawEl.value.trim().slice(0, 20);
    $("#qm-dst").value = "";
    qm.showModal();
    setTimeout(() => ($("#qm-src").value ? $("#qm-dst") : $("#qm-src")).focus(), 40);
  });
  $("#qm-cancel").addEventListener("click", () => qm.close());
  $("#qm-ok").addEventListener("click", async () => {
    const src = $("#qm-src").value.trim();
    const dst = $("#qm-dst").value.trim();
    if (!src || !dst) return toast("両方の言葉を入力してください", "err");
    try {
      await api("/api/quick_dict", { src, dst, also_hotword: $("#qm-hot").checked });
      qm.close();
      toast(`辞書に登録しました: ${src} → ${dst}`);
    } catch (e) { toast(e.message, "err"); }
  });

  $("#btn-learn-manual").addEventListener("click", async () => {
    const h = state.history[selectedIdx];
    if (!h) return;
    const after = $("#detail-final").value;
    try {
      const r = await api("/api/learn_manual", { before: h.text, after });
      if (r.added > 0) {
        toast(`学習候補に追加しました (${r.added}件)`);
        loadState();
      } else {
        toast("差分が見つかりませんでした（誤認識語を直してから押してください）", "err");
      }
    } catch (e) { toast(e.message, "err"); }
  });

  // ×で消した候補の一覧（「戻す」で元どおりにする）
  function renderDismissed() {
    const list = state.dismissed || [];
    $("#dismissed-box").hidden = !list.length;
    $("#dismissed-count").textContent = String(list.length);
    const box = $("#dismissed-list");
    box.innerHTML = "";
    for (const c of list) {
      const row = document.createElement("div");
      row.className = "dismissed-row";
      const pair = document.createElement("span");
      pair.className = "pair";
      pair.textContent = `${c.src} → ${c.dst}`;
      pair.title = c.example_before ? `${c.example_before} → ${c.example_after}` : "";
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "btn sm";
      btn.textContent = "戻す";
      btn.addEventListener("click", async () => {
        try {
          await api("/api/candidates/restore", c);
          toast(`候補に戻しました: ${c.src} → ${c.dst}`);
          loadState();
        } catch (e) { toast(e.message, "err"); }
      });
      row.append(pair, btn);
      box.appendChild(row);
    }
  }

  function renderCandidates() {
    renderDismissed();
    const box = $("#cand-list");
    box.innerHTML = "";
    if (!state.candidates.length) {
      box.innerHTML = '<div class="empty">学習候補はありません（貼り付け後に手で直すと自動でここに出ます）</div>';
      return;
    }
    for (const c of state.candidates) {
      const card = document.createElement("div");
      card.className = "cand-card";
      card.innerHTML = `
        <div style="flex:1;min-width:200px">
          <div class="cand-pair">
            <span class="src">${esc(c.src)}</span>
            <span class="muted">→</span>
            <span class="dst">${esc(c.dst)}</span>
            <span class="tag">${Number(c.count) || 0}回</span>
          </div>
          ${c.example_before ? `<div class="cand-ex">${esc(c.example_before)} → ${esc(c.example_after)}</div>` : ""}
        </div>
        <div class="btn-row">
          <button type="button" class="btn primary sm" data-act="ok">辞書に登録</button>
          <button type="button" class="btn sm" data-act="later">あとで</button>
          <button type="button" class="btn sm" data-act="no" title="この候補を消します（同じ直しをまたしたら、もう一度出します。自動では登録しません）" aria-label="この候補を消す">×</button>
        </div>`;
      card.querySelector('[data-act="ok"]').addEventListener("click", async () => {
        await api("/api/candidates/approve", { src: c.src, dst: c.dst });
        toast(`辞書に登録しました: ${c.src} → ${c.dst}`);
        loadState();
      });
      card.querySelector('[data-act="later"]').addEventListener("click", () => {
        card.remove();
        toast("あとで、もう一度出します");
      });
      card.querySelector('[data-act="no"]').addEventListener("click", async () => {
        await api("/api/candidates/reject", { src: c.src, dst: c.dst });
        loadState();
        toastAction(`候補から消しました: ${c.src} → ${c.dst}`, "元に戻す", async () => {
          try {
            await api("/api/candidates/restore", c);
            toast(`元に戻しました: ${c.src} → ${c.dst}`);
            loadState();
          } catch (e) {
            toast(e.message, "err");
          }
        });
      });
      box.appendChild(card);
    }
  }

  // ---- Dictionary ----
  $$("[data-dtab]").forEach((b) => {
    b.addEventListener("click", () => {
      $$("[data-dtab]").forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
      for (const k of ["rep", "snip", "hot", "fil", "std"]) { const el = $(`#dtab-${k}`); if (el) el.hidden = k !== b.dataset.dtab; }
    });
  });

  async function loadDict() {
    dictData = await api("/api/dict");
    renderDict();
  }

  // 置き換えは「正しい言葉」ごとにまとめて表示する。どこを直しても、少し待つと自動で保存する
  function renderReplacements() {
    const list = $("#rep-list");
    const q = ($("#rep-filter").value || "").trim().toLowerCase();
    // 並び順: 新しく登録した言葉が上（登録すると優先語の末尾に入るので、優先語の順をあとに数える）
    const srcs = new Map();
    for (const [src, dst] of Object.entries(dictData.replacements || {})) {
      if (!srcs.has(dst)) srcs.set(dst, []);
      srcs.get(dst).push(src);
    }
    const groups = new Map();
    for (const dst of srcs.keys()) groups.set(dst, srcs.get(dst));
    for (const w of dictData.hotwords || []) {
      const list = srcs.get(w) || [];
      groups.delete(w);
      groups.set(w, list);
    }
    list.innerHTML = "";
    const keys = [...groups.keys()].reverse().filter((dst) => !q || dst.toLowerCase().includes(q)
      || groups.get(dst).some((s) => s.toLowerCase().includes(q)));
    if (!keys.length) {
      list.innerHTML = `<div class="empty">${q ? "見つかりません" : "まだ登録がありません"}</div>`;
      return;
    }
    const frag = document.createDocumentFragment();
    for (const dst of keys) {
      const row = document.createElement("div");
      row.className = "rep-row";
      row.innerHTML = `
        <input class="rep-dst" value="${esc(dst)}" title="ここを書き換えると、まとめて直ります">
        <div class="rep-srcs"></div>
        <button type="button" class="icon-x" title="この行を全部消す">×</button>`;
      const srcBox = row.querySelector(".rep-srcs");
      for (const src of groups.get(dst)) {
        const chip = document.createElement("span");
        chip.className = "src-chip";
        chip.innerHTML = `<span class="src-text" contenteditable="plaintext-only" spellcheck="false" title="クリックで直せます">${esc(src)}</span><button type="button" title="消す">×</button>`;
        const txt = chip.querySelector(".src-text");
        const commitSrc = () => {
          const v = txt.textContent.trim();
          if (v === src) return;
          delete dictData.replacements[src];
          if (v) dictData.replacements[v] = dst;
          changed(false, "rep");
        };
        txt.addEventListener("blur", commitSrc);
        txt.addEventListener("keydown", (e) => {
          if (e.key === "Enter") { e.preventDefault(); txt.blur(); }
          if (e.key === "Escape") { txt.textContent = src; txt.blur(); }
        });
        chip.querySelector("button").addEventListener("click", () => {
          delete dictData.replacements[src];
          changed(false, "rep");
        });
        srcBox.appendChild(chip);
      }
      const add = document.createElement("input");
      add.className = "src-add";
      add.placeholder = "＋ 言い方を追加";
      add.addEventListener("keydown", async (e) => {
        if (e.key !== "Enter") return;
        const v = add.value.trim();
        if (!v || !(await okToReplace(v, dst))) return;
        add.value = "";
        dictData.replacements[v] = dst;
        changed(true, "rep");
      });
      add.addEventListener("blur", async () => {
        if (confirmOpen()) return;   // 確認の窓が開いて欄から外れただけ（Enter の側で聞いている）
        const v = add.value.trim();
        if (v && (await okToReplace(v, dst))) { add.value = ""; dictData.replacements[v] = dst; changed(false, "rep"); }
      });
      srcBox.appendChild(add);

      const dstIn = row.querySelector(".rep-dst");
      const commitDst = () => {
        const v = dstIn.value.trim();
        if (v === dst) return;
        if (!v) { dstIn.value = dst; return; }
        for (const s of groups.get(dst)) dictData.replacements[s] = v;
        dictData.hotwords = (dictData.hotwords || []).map((w) => (w === dst ? v : w));
        changed(false, "hot");
      };
      dstIn.addEventListener("blur", commitDst);
      dstIn.addEventListener("keydown", (e) => {
        if (e.key === "Enter") dstIn.blur();
        if (e.key === "Escape") { dstIn.value = dst; dstIn.blur(); }
      });
      row.querySelector(".icon-x").addEventListener("click", () => {
        for (const s of groups.get(dst)) delete dictData.replacements[s];
        dictData.hotwords = (dictData.hotwords || []).filter((w) => w !== dst);
        changed(false, "hot");
      });
      frag.appendChild(row);
    }
    list.replaceChildren(frag);
  }

  // 短い言葉を置き換えると、ふだんの言葉まで変わってしまう。そのときだけ確かめる
  async function okToReplace(src, dst) {
    if ([...src].length > 3) return true;
    return askConfirm(
      "短い言葉です",
      `「${src}」は短い言葉なので、ふだん「${src}」と話したときも、全部「${dst}」になります。\n登録しますか？`,
      "登録する", "やめる");
  }

  let saveTimer = null;
  function renderHotwordChips() {
    renderChips("#hot-chips", dictData.hotwords, (w) => {
      dictData.hotwords = dictData.hotwords.filter((x) => x !== w);
      changed(false, "hot");
    });
  }
  function renderFillerChips() {
    renderChips("#fil-chips", dictData.fillers, (w) => {
      dictData.fillers = dictData.fillers.filter((x) => x !== w);
      changed(false, "fil");
    });
  }
  function changed(refocusAdd = false, scope = "all") {
    const focusDst = refocusAdd ? document.activeElement?.closest(".rep-row")?.querySelector(".rep-dst")?.value : null;
    if (scope === "rep") {
      renderReplacements();
      updatePreview();
    } else if (scope === "snip") {
      renderSnippets();
    } else if (scope === "hot") {
      renderHotwordChips();
      renderReplacements();
      updatePreview();
    } else if (scope === "fil") {
      renderFillerChips();
    } else if (scope !== "std") {
      renderDict();
    }
    if (focusDst) {
      const row = [...$$(".rep-row")].find((r) => r.querySelector(".rep-dst").value === focusDst);
      row?.querySelector(".src-add")?.focus();
    }
    $("#dict-save-state").textContent = "保存しています…";
    clearTimeout(saveTimer);
    saveTimer = setTimeout(saveDict, 600);
  }

  async function saveDict() {
    try {
      await api("/api/dict", {
        replacements: dictData.replacements,
        snippets: dictData.snippets || {},
        hotwords: dictData.hotwords,
        fillers: dictData.fillers,
        builtin_off: dictData.builtin_off,
      });
      $("#dict-save-state").textContent = "✓ 保存しました";
    } catch (e) {
      $("#dict-save-state").textContent = "";
      toast(e.message, "err");
    }
  }

  // 定型文: 合言葉だけを言うと、登録した文を入れる
  function renderSnippets() {
    const list = $("#snip-list");
    list.innerHTML = "";
    const entries = Object.entries(dictData.snippets || {});
    if (!entries.length) {
      list.innerHTML = '<div class="empty">まだ登録がありません</div>';
      return;
    }
    for (const [key, body] of entries) {
      const row = document.createElement("div");
      row.className = "snip-row";
      row.innerHTML = `<input class="rep-dst snip-k" title="合言葉"><span class="muted">→</span>
        <textarea class="inp snip-b" rows="1" title="入れる文"></textarea>
        <button type="button" class="icon-x" title="消す">×</button>`;
      const k = row.querySelector(".snip-k");
      const b = row.querySelector(".snip-b");
      k.value = key;
      b.value = body;
      b.rows = Math.min(5, Math.max(1, String(body).split("\n").length));
      const commit = () => {
        const nk = k.value.trim();
        const nb = b.value;
        if (!nk || !nb) { k.value = key; b.value = body; return; }
        if (nk === key && nb === body) return;
        const next = {};
        for (const [kk, vv] of Object.entries(dictData.snippets)) {
          if (kk === key) next[nk] = nb; else if (kk !== nk) next[kk] = vv;
        }
        dictData.snippets = next;
        changed(false, "snip");
      };
      k.addEventListener("blur", commit);
      b.addEventListener("blur", commit);
      k.addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.isComposing) k.blur(); });
      row.querySelector(".icon-x").addEventListener("click", () => {
        delete dictData.snippets[key];
        changed(false, "snip");
      });
      list.appendChild(row);
    }
  }

  function renderDict() {
    renderReplacements();
    renderSnippets();
    updatePreview();
    renderHotwordChips();
    renderFillerChips();

    // Builtin
    const stbody = $("#std-tbody");
    stbody.innerHTML = "";
    const offSet = new Set(dictData.builtin_off || []);
    const frag = document.createDocumentFragment();
    for (const [src, dst] of Object.entries(dictData.builtin_terms || {})) {
      const tr = document.createElement("tr");
      const checked = !offSet.has(src);
      tr.innerHTML = `<td>${esc(src)}</td><td>${esc(dst)}</td><td>
        <label class="switch"><input type="checkbox" ${checked ? "checked" : ""}><span class="track"></span></label>
      </td>`;
      tr.querySelector("input").addEventListener("change", (e) => {
        if (e.target.checked) offSet.delete(src); else offSet.add(src);
        dictData.builtin_off = Array.from(offSet);
        changed(false, "std");
      });
      frag.appendChild(tr);
    }
    stbody.replaceChildren(frag);
  }

  function renderChips(sel, arr, onRemove) {
    const box = $(sel);
    if (!box) return;
    box.innerHTML = "";
    for (const w of arr || []) {
      const span = document.createElement("span");
      span.className = "chip";
      span.innerHTML = `${esc(w)} <button type="button" title="削除">×</button>`;
      span.querySelector("button").addEventListener("click", () => onRemove(w));
      box.appendChild(span);
    }
  }

  $("#btn-rep-add").addEventListener("click", async () => {
    const s = $("#rep-src").value.trim();
    let d = $("#rep-dst").value.trim();
    if (!d) return toast("正しい言葉を入れてください", "err");
    const known = [...(dictData.hotwords || []), ...Object.values(dictData.replacements || {})]
      .find((w) => w !== d && w.toLowerCase() === d.toLowerCase());
    if (known && await askConfirm(
      "似た言葉があります",
      `「${known}」がすでに登録されています。そちらにまとめますか？\n（「別にする」なら「${d}」を別の言葉として登録します）`,
      `「${known}」にまとめる`, "別にする")) {
      d = known;
    }
    if (s && !(await okToReplace(s, d))) return;
    if (s) dictData.replacements[s] = d;
    if (!(dictData.hotwords || []).includes(d)) dictData.hotwords = [...(dictData.hotwords || []), d];
    $("#rep-src").value = "";
    $("#rep-dst").value = "";
    changed(false, "hot");
    $("#rep-dst").focus();
  });
  $("#btn-hot-add").addEventListener("click", () => {
    const w = $("#hot-in").value.trim();
    if (!w) return;
    if (!dictData.hotwords.includes(w)) dictData.hotwords.push(w);
    $("#hot-in").value = "";
    changed(false, "hot");
  });
  $("#btn-fil-add").addEventListener("click", () => {
    const w = $("#fil-in").value.trim();
    if (!w) return;
    if (!dictData.fillers.includes(w)) dictData.fillers.push(w);
    $("#fil-in").value = "";
    changed(false, "fil");
  });
  $("#btn-fil-reset").addEventListener("click", () => {
    dictData.fillers = [...(dictData.default_fillers || [])];
    changed(false, "fil");
  });
  $("#btn-snip-add").addEventListener("click", () => {
    const k = $("#snip-key").value.trim();
    const b = $("#snip-body").value;
    if (!k || !b.trim()) return toast("合言葉と、入れる文の両方を入れてください", "err");
    dictData.snippets = { ...(dictData.snippets || {}), [k]: b };
    $("#snip-key").value = "";
    $("#snip-body").value = "";
    changed(false, "snip");
    $("#snip-key").focus();
  });
  $("#snip-key").addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.isComposing) $("#snip-body").focus(); });
  $("#rep-test-in").addEventListener("input", updatePreview);
  bindDebouncedSearch($("#rep-filter"), renderReplacements, 120);
  for (const [inp, btn] of [["#rep-dst", "#btn-rep-add"], ["#rep-src", "#btn-rep-add"], ["#hot-in", "#btn-hot-add"], ["#fil-in", "#btn-fil-add"]]) {
    $(inp).addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.isComposing) $(btn).click();
    });
  }

  function updatePreview() {
    const sample = $("#rep-test-in").value;
    if (!sample) { $("#rep-test-out").textContent = "（結果）"; return; }
    let out = sample;
    const entries = Object.entries(dictData.replacements || {}).sort((a, b) => b[0].length - a[0].length);
    for (const [src, dst] of entries) {
      out = out.split(src).join(dst);
    }
    $("#rep-test-out").textContent = out;
  }



  let lastExtDictsVal = "";
  function renderExternalDictStatuses(list) {
    const box = $("#ext-dict-status");
    const note = $("#ext-dict-note");
    if (!box) return;
    box.innerHTML = "";
    const items = Array.isArray(list) ? list : [];
    if (!items.length) {
      if (note) note.textContent = "外部 TSV は設定されていません";
      return;
    }
    let totalEntries = 0;
    let okCount = 0;
    for (const x of items) {
      if (x.ok) {
        okCount += 1;
        totalEntries += Number(x.entries) || 0;
      }
      const row = document.createElement("div");
      row.className = "ext-dict-item";
      const badge = document.createElement("span");
      badge.className = `ext-badge ${x.ok ? "ok-text" : "err-text"}`;
      badge.textContent = x.ok ? `✓ ${Number(x.entries) || 0}件` : "✕ 読込失敗";
      const pathEl = document.createElement("span");
      pathEl.className = "ext-path";
      pathEl.textContent = x.path || "";
      if (!x.ok && x.error) pathEl.title = x.error;
      row.append(badge, pathEl);
      box.appendChild(row);
    }
    if (note) {
      note.textContent = `${okCount}/${items.length} ファイル読込済み（計 ${totalEntries} 件）`;
    }
  }
  const btnExtReload = $("#btn-ext-dict-reload");
  if (btnExtReload) {
    btnExtReload.addEventListener("click", async () => {
      btnExtReload.disabled = true;
      try {
        const r = await api("/api/external_dict/reload", {});
        renderExternalDictStatuses(r.statuses || []);
        toast("外部 TSV 辞書を再読込しました");
      } catch (e) {
        toast(e.message, "err");
      } finally {
        btnExtReload.disabled = false;
      }
    });
  }

  // ---- Settings ----
  async function loadSettings() {
    settingsLoading = true;
    try { await loadSettingsInner(); } finally { settingsLoading = false; }
  }
  async function loadSettingsInner() {
    const s = await api("/api/settings");
    $("#set-hotkey").textContent = friendlyKey(s.hotkey);
    $("#set-hotkey-extra").textContent = s.hotkey_extra ? friendlyKey(s.hotkey_extra) : "なし";
    $("#btn-clr-hk2").hidden = !s.hotkey_extra;
    currentAiHotkey = s.ai_hotkey || "";
    $("#set-ai-hotkey").textContent = currentAiHotkey ? friendlyKey(currentAiHotkey) : "なし";
    $("#btn-clr-ai").hidden = !currentAiHotkey;
    $$('input[name="hotkey_mode"]').forEach((r) => { r.checked = r.value === s.hotkey_mode; });
    $("#set-double-tap").checked = s.double_tap_handsfree !== false;
    $("#double-tap-row").hidden = s.hotkey_mode !== "hold";
    $("#set-auto-stop").checked = !!s.auto_stop_on_silence;
    $("#set-silence-sec").value = s.silence_stop_sec;
    $("#set-cancel-key").value = s.cancel_key;
    $("#set-max-sec").value = s.max_duration_sec;
    const micSel = $("#set-mic");
    micSel.innerHTML = "";
    for (const m of s.microphones || []) {
      const opt = document.createElement("option");
      opt.value = m; opt.textContent = m;
      if (m === s.microphone) opt.selected = true;
      micSel.appendChild(opt);
    }
    const gainDb = Math.round(Number(s.mic_gain_db || 0));
    $("#set-mic-gain").value = String(Math.max(-20, Math.min(20, gainDb)));
    $("#set-mic-gain-val").textContent = `${gainDb > 0 ? "+" : ""}${gainDb} dB`;
    const alphaSel = $("#set-keywords-alpha");
    const alphaVal = Number(s.keywords_alpha || 0);
    const alphaStr = alphaVal <= 0 ? "0" : String(alphaVal);
    alphaSel.value = [...alphaSel.options].some((o) => o.value === alphaStr) ? alphaStr : "0";
    $("#set-retention").value = s.retention_policy || "forever";
    $("#set-privacy-guard").checked = s.privacy_guard !== false;
    const extVal = (s.external_dict_paths || []).join("\n");
    $("#set-ext-dicts").value = extVal;
    lastExtDictsVal = extVal;
    renderExternalDictStatuses(s.external_dict_statuses || []);
    $("#set-startup").checked = !!s.startup_enabled;
    $("#set-strip-period").checked = !!s.strip_trailing_period;
    $("#set-fillers").checked = !!s.remove_fillers;
    $("#set-normalize").checked = !!s.normalize_text;
    $("#set-voice-cmd").checked = !!s.voice_commands;
    $("#set-undo-cmd").checked = !!s.undo_voice_command;
    $("#set-live-seg").checked = !!s.live_segmentation;
    $("#set-keep-mic").checked = !!s.keep_mic_open;
    $("#set-overlay-pin").checked = !!s.overlay_pinned;
    $("#set-mute-other").checked = !!s.mute_other_audio;
    $$('input[name="rec_indicator"]').forEach((r) => { r.checked = r.value === (s.recording_indicator || "pill"); });
    $$('input[name="overlay_place"]').forEach((r) => { r.checked = r.value === (s.overlay_place || "bottom"); });
    $("#set-overlay-pin").disabled = !s.overlay_pinned;
    $("#set-app-rules").checked = !!s.app_specific_rules;
    $("#app-rules-row").hidden = !!s.strip_trailing_period;
    $("#set-learn-edits").checked = !!s.learn_from_edits;
    $("#set-auto-learn").value = s.auto_learn_after_count;
    $("#set-restore-cb").checked = !!s.restore_clipboard;
    $("#set-beep").checked = !!s.beep_enabled;
    $("#set-overlay").checked = !!s.show_overlay;
    $("#set-servers").value = (s.server_urls || []).join("\n");
    serverNames = { ...(s.server_names || {}) };
    serverInfo = { ...(s.server_info || {}) };
    preferredServer = s.preferred_server || "";
    Object.keys(serverNames).forEach((u) => userNamed.add(u));
    renderFound(savedAsFound());
    const placeVal = s.recognition_place || "local";
    $$('input[name="rec_place"]').forEach((r) => { r.checked = r.value === placeVal; });
    $$('input[name="local_model"]').forEach((r) => { r.checked = r.value === (s.local_model || "haas-ja-v1.0"); });
    $("#local-model-fields").hidden = placeVal === "server";
    $("#server-fields").hidden = placeVal !== "server";
    $("#set-local-fb").checked = !!s.local_fallback;
    renderLocalModels(s.local_models || [], s.local_setup || null);
    if (s.local_setup && s.local_setup.running) pollLocalSetup();
    renderServerModelBox();
    $$('input[name="dict_share"]').forEach((r) => { r.checked = r.value === (s.dict_share || ""); });
    $("#set-dict-folder").value = s.dict_share_folder || "";
    $("#set-dict-name").value = s.dict_share_name || "shared";
    $("#dict-folder-fields").hidden = (s.dict_share || "") !== "folder";
    loadDictSync();
    llmProviders = s.llm_providers || {};
    llmKeySet = s.llm_key_set || {};
    $("#set-llm-provider").value = (s.llm_provider === "ollama")
      ? ((s.recognition_place === "server" && serverLines().length) ? "server" : "")
      : (s.llm_provider || "");
    $("#set-llm-model").value = s.llm_model || "";
    $("#set-llm-auto").checked = !!s.llm_auto_refine;
    $("#set-llm-protect").checked = s.llm_protect_terms !== false;
    $("#set-left-context").checked = s.use_left_context !== false;
    $$('input[name="llm_refine_mode"]').forEach((r) => {
      r.checked = r.value === (s.llm_refine_mode || "restructure");
    });
    $("#set-llm-key").value = "";
    renderLlmFields();
  }

  // ---- AI で整える ----
  let llmProviders = {};
  let llmKeySet = {};
  let currentAiHotkey = "";
  let chatgptPollTimer = null;
  function updateManualAiKeyVisibility() {
    $("#llm-manual-key-wrap").hidden = $("#set-llm-auto").checked && !currentAiHotkey;
  }
  $("#set-llm-auto").addEventListener("change", updateManualAiKeyVisibility);
  async function refreshChatgptStatus() {
    try {
      const st = await api("/api/chatgpt/status");
      const label = $("#chatgpt-status");
      const btnIn = $("#btn-chatgpt-signin");
      const btnOut = $("#btn-chatgpt-signout");
      if (st.signing_in) {
        label.textContent = "ブラウザでサインインを待っています…";
        btnIn.disabled = true;
        btnOut.hidden = true;
      } else if (st.signed_in) {
        label.textContent = st.email
          ? `サインイン済み: ${st.email}${st.plan_usage ? "（プラン利用）" : ""}`
          : "サインイン済み";
        btnIn.disabled = false;
        btnIn.textContent = "サインインし直す";
        btnOut.hidden = false;
        if (chatgptPollTimer) { clearInterval(chatgptPollTimer); chatgptPollTimer = null; }
      } else {
        label.textContent = st.error ? `エラー: ${st.error}` : "未サインイン";
        btnIn.disabled = false;
        btnIn.textContent = "ChatGPT でサインイン";
        btnOut.hidden = true;
        if (chatgptPollTimer && !st.signing_in) { clearInterval(chatgptPollTimer); chatgptPollTimer = null; }
      }
    } catch (_) {}
  }
  $("#btn-chatgpt-signin").addEventListener("click", async () => {
    try {
      await api("/api/chatgpt/signin", {});
      toast("ブラウザで ChatGPT のサインインを完了してください");
      refreshChatgptStatus();
      if (chatgptPollTimer) clearInterval(chatgptPollTimer);
      chatgptPollTimer = setInterval(refreshChatgptStatus, 1500);
    } catch (e) { toast(e.message, "err"); }
  });
  $("#btn-chatgpt-signout").addEventListener("click", async () => {
    try {
      await api("/api/chatgpt/signout", {});
      toast("ChatGPT からサインアウトしました");
      refreshChatgptStatus();
    } catch (e) { toast(e.message, "err"); }
  });

  function updateActiveModelChip() {
    const cur = $("#set-llm-model").value.trim();
    for (const chip of $$("#llm-model-chips .model-chip")) {
      chip.classList.toggle("active", chip.dataset.model === cur);
    }
  }

  function normUrl(u) {
    return String(u || "").trim().replace(/\/+$/, "");
  }
  function findServerInfoByUrl(url) {
    const n = normUrl(url);
    if (!n) return null;
    if (serverInfo[url]) return serverInfo[url];
    if (serverInfo[n]) return serverInfo[n];
    for (const [k, v] of Object.entries(serverInfo)) {
      if (normUrl(k) === n) return v;
    }
    return null;
  }
  function findServerNameByUrl(url) {
    const n = normUrl(url);
    if (!n) return "";
    for (const [k, v] of Object.entries(serverNames)) {
      if (normUrl(k) === n && String(v || "").trim()) return String(v).trim();
    }
    return "";
  }
  function primaryServerMeta() {
    const place = ($('input[name="rec_place"]:checked') || {}).value || "local";
    const lines = serverLines();
    const target = (preferredServer && lines.includes(preferredServer)) ? preferredServer : (lines[0] || "");
    const info = findServerInfoByUrl(target);
    const name = (target && (findServerNameByUrl(target) || (info && info.name) || ipOf(target))) || "認識サーバー";
    let aiTarget = "";
    let aiInfo = null;
    if (place === "server") {
      if (info && info.ai_available) {
        aiTarget = target;
        aiInfo = info;
      } else {
        for (const u of lines) {
          const inf = findServerInfoByUrl(u);
          if (inf && inf.ai_available) {
            aiTarget = u;
            aiInfo = inf;
            break;
          }
        }
      }
    }
    const aiName = aiTarget
      ? (findServerNameByUrl(aiTarget) || (aiInfo && aiInfo.name) || ipOf(aiTarget))
      : name;
    const aiModel = (aiInfo && aiInfo.ai_model) || "";
    return { place, target, info, name, aiAvailable: !!aiTarget, aiTarget, aiName, aiModel };
  }
  function syncLlmServerUi() {
    const meta = primaryServerMeta();
    const opt = $("#opt-llm-server");
    if (opt) {
      opt.textContent = meta.aiAvailable
        ? `${meta.aiName} の AI（Ollama）を使う（おすすめ）`
        : (meta.place === "server" && meta.target)
          ? `${meta.name}（認識サーバー）の AI を使う（おすすめ）`
          : "認識サーバーの AI を使う（Mac 等・おすすめ）";
    }
    const el = $("#llm-server-status");
    if (el) {
      el.classList.remove("ok-text", "err-text");
      if (meta.place !== "server" || !meta.target) {
        el.textContent = "先に「声を文字にする場所」で「別のパソコン」を設定してください";
        el.classList.add("err-text");
      } else if (meta.aiAvailable) {
        el.textContent = `✓ ${meta.aiName} の AI（${meta.aiModel || "設定済み"}）を使えます`;
        el.classList.add("ok-text");
      } else if (meta.info) {
        el.textContent = `${meta.name} のサーバー側で AI 整形が有効になっていません（サーバー側で許可設定すると使えます）`;
      } else {
        el.textContent = `${meta.name} の状態を確認中です（「接続テスト」で確かめられます）`;
      }
    }
  }

  function renderLlmFields() {
    const p = $("#set-llm-provider").value;
    const info = llmProviders[p] || {};
    const isChatgpt = p === "chatgpt";
    const isServer = p === "server";
    $("#llm-intro").textContent = isServer
      ? "話した文を、認識役のパソコン（Mac 等）のサーバー内部にある AI で整えます。音声も文字も外部の会社に送られず、Ollama の外部公開も不要です。"
      : "話した文を外部の AI サーバーに送って、句読点や誤変換・言い直しを整えます。送るのは文字だけで、音声は送りません。";
    $("#llm-fields").hidden = !p;
    $("#llm-server-row").hidden = !isServer;
    $("#llm-server-note").hidden = !isServer;
    $("#llm-chatgpt-row").hidden = !isChatgpt;
    $("#llm-chatgpt-note").hidden = !isChatgpt;
    $("#llm-model-row").hidden = isServer;
    syncLlmServerUi();
    if (isChatgpt) {
      refreshChatgptStatus();
    }
    const has = !!llmKeySet[p];
    $("#llm-key-wrap").hidden = isChatgpt || isServer;
    $("#set-llm-key").placeholder = has ? "保存してあります（変えるときだけ貼り付け）" : "ここに貼り付け";
    $("#btn-llm-key-clear").hidden = !has;
    const note = $("#llm-key-note");
    note.textContent = "";
    if (info.key_url) {
      note.append("API キーは ");
      const a = document.createElement("a");
      a.href = info.key_url; a.target = "_blank"; a.rel = "noopener"; a.textContent = "ここ";
      note.append(a, " で作れます（使った分だけ料金がかかります）。キーは、このパソコンでしか読めない形で保存します");
    }
    $("#set-llm-model").placeholder = info.model || "";
    $("#llm-model-chips").hidden = true;
    $("#llm-model-chips").innerHTML = "";
    const st = $("#llm-test-status");
    st.textContent = "設定した AI に通信できるか確認します";
    st.classList.remove("err-text", "ok-text");
    updateManualAiKeyVisibility();
  }
  function renderLlmModelOptions(models) {
    const list = $("#llm-model-list");
    const chips = $("#llm-model-chips");
    list.innerHTML = "";
    chips.innerHTML = "";
    for (const m of models) {
      const o = document.createElement("option");
      o.value = m;
      list.appendChild(o);
    }
    for (const m of models.slice(0, 24)) {
      const chip = document.createElement("button");
      chip.type = "button";
      chip.className = "model-chip";
      chip.dataset.model = m;
      chip.textContent = m;
      chip.addEventListener("click", () => {
        $("#set-llm-model").value = m;
        updateActiveModelChip();
        $("#set-llm-model").dispatchEvent(new Event("change", { bubbles: true }));
      });
      chips.appendChild(chip);
    }
    chips.hidden = models.length === 0;
    updateActiveModelChip();
  }

  function llmBody() {
    return {
      provider: $("#set-llm-provider").value,
      model: $("#set-llm-model").value.trim(),
      api_key: $("#set-llm-key").value.trim(),
    };
  }
  $("#set-llm-provider").addEventListener("change", () => {
    $("#set-llm-model").value = "";   // 頼む先を変えたら、その AI のはじめのモデルにする
    $("#llm-model-list").innerHTML = "";
    renderLlmFields();
  });
  $("#set-llm-model").addEventListener("input", updateActiveModelChip);
  $("#btn-llm-key-clear").addEventListener("click", async () => {
    try {
      await saveSettings(true, { llm_api_key_clear: true });
      toast("API キーを消しました");
      loadSettings();
    } catch (err) { toast(err.message, "err"); }
  });
  $("#btn-llm-models").addEventListener("click", async () => {
    const btn = $("#btn-llm-models");
    btn.disabled = true;
    try {
      const r = await api("/api/llm/models", llmBody());
      const models = r.models || [];
      if (models.length === 1 && !$("#set-llm-model").value.trim()) {
        $("#set-llm-model").value = models[0];
        $("#set-llm-model").dispatchEvent(new Event("change", { bubbles: true }));
      }
      renderLlmModelOptions(models);
      toast(models.length ? `${models.length} 個のモデルが見つかりました` : "使えるモデルが見つかりませんでした");
    } catch (err) {
      toast(err.message, "err");
    } finally { btn.disabled = false; }
  });
  $("#btn-llm-test").addEventListener("click", async () => {
    const btn = $("#btn-llm-test");
    const st = $("#llm-test-status");
    const provider = $("#set-llm-provider").value;
    btn.disabled = true;
    st.textContent = "接続を確認しています…（初回ロード時は数秒かかります）";
    st.classList.remove("err-text", "ok-text");
    try {
      const r = await api("/api/llm/test", llmBody());
      st.textContent = `✓ 接続できました（${r.model}・${(r.ms / 1000).toFixed(1)} 秒）`;
      st.classList.add("ok-text");
      if (provider === "server") {
        const meta = primaryServerMeta();
        if (meta.target) {
          serverInfo[meta.target] = {
            ...(findServerInfoByUrl(meta.target) || {}),
            ai_available: true,
            ai_model: r.model || "",
          };
          syncLlmServerUi();
        }
      }
    } catch (err) {
      st.textContent = err.message;
      st.classList.add("err-text");
    } finally { btn.disabled = false; }
  });

  $("#btn-cap-hk").addEventListener("click", async () => {
    await api("/api/capture_hotkey", {});
    toast("割り当てたいキー／マウスボタンを押してください（Escで中止）");
    setTimeout(loadSettings, 2500);
  });
  // 次に押したキーが設定されるまで、少しのあいだ設定を読み直す（押すのが遅くても表示が追いつくように）
  async function waitForKeyChange(field, before) {
    for (let i = 0; i < 20; i++) {
      await new Promise((r) => setTimeout(r, 500));
      const s = await api("/api/state?header_only=1");
      if ((s[field] || "") !== (before || "")) { loadSettings(); loadHeader(); return; }
    }
    loadSettings();
  }
  $("#btn-cap-hk2").addEventListener("click", async () => {
    const before = (await api("/api/state?header_only=1")).hotkey_extra;
    await api("/api/capture_extra_hotkey", {});
    toast("もう 1 つの録音キーにしたいキーか、マウスのボタンを押してください（Escで中止）");
    waitForKeyChange("hotkey_extra", before);
  });
  $("#btn-clr-hk2").addEventListener("click", async () => {
    await api("/api/clear_extra_hotkey", {});
    toast("もう 1 つの録音キーを外しました");
    loadSettings();
    loadHeader();
  });
  $("#btn-cap-ai").addEventListener("click", async () => {
    const before = currentAiHotkey;
    await api("/api/capture_ai_hotkey", {});
    toast("10 秒以内に割り当てたいキーを押してください（Esc で中止）");
    waitForKeyChange("ai_hotkey", before);
  });
  $("#btn-clr-ai").addEventListener("click", async () => {
    await api("/api/clear_ai_hotkey", {});
    currentAiHotkey = "";
    toast("AI 整形キーを外しました");
    await loadSettings();
    updateManualAiKeyVisibility();
  });

  async function saveSettings(quiet = false, extra = {}) {
    const modeEl = $('input[name="hotkey_mode"]:checked');
    const res = await api("/api/settings", {
        hotkey_mode: modeEl ? modeEl.value : "toggle",
        double_tap_handsfree: $("#set-double-tap").checked,
        mic_gain_db: parseFloat($("#set-mic-gain").value || "0"),
        keywords_alpha: parseFloat($("#set-keywords-alpha").value || "0"),
        retention_policy: $("#set-retention").value || "forever",
        privacy_guard: $("#set-privacy-guard").checked,
        external_dict_paths: $("#set-ext-dicts").value,
        auto_stop_on_silence: $("#set-auto-stop").checked,
        silence_stop_sec: parseFloat($("#set-silence-sec").value || "1.8"),
        cancel_key: $("#set-cancel-key").value.trim(),
        max_duration_sec: parseInt($("#set-max-sec").value || "120", 10),
        microphone: $("#set-mic").value,
        startup_enabled: $("#set-startup").checked,
        strip_trailing_period: $("#set-strip-period").checked,
        remove_fillers: $("#set-fillers").checked,
        normalize_text: $("#set-normalize").checked,
        voice_commands: $("#set-voice-cmd").checked,
        undo_voice_command: $("#set-undo-cmd").checked,
        live_segmentation: $("#set-live-seg").checked,
        keep_mic_open: $("#set-keep-mic").checked,
        overlay_pinned: $("#set-overlay-pin").checked,
        mute_other_audio: $("#set-mute-other").checked,
        recording_indicator: ($('input[name="rec_indicator"]:checked') || {}).value || "pill",
        overlay_place: ($('input[name="overlay_place"]:checked') || {}).value || "bottom",
        app_specific_rules: $("#set-app-rules").checked,
        learn_from_edits: $("#set-learn-edits").checked,
        auto_learn_after_count: parseInt($("#set-auto-learn").value || "2", 10),
        restore_clipboard: $("#set-restore-cb").checked,
        beep_enabled: $("#set-beep").checked,
        show_overlay: $("#set-overlay").checked,
        server_urls: $("#set-servers").value,
        server_names: Object.fromEntries(serverLines().filter((u) => serverNames[u]).map((u) => [u, serverNames[u]])),
        preferred_server: serverLines().includes(preferredServer) ? preferredServer : "",
        recognition_place: ($('input[name="rec_place"]:checked') || {}).value || "local",
        local_model: ($('input[name="local_model"]:checked') || {}).value || "haas-ja-v1.0",
        local_fallback: $("#set-local-fb").checked,
        dict_share: dictShareValue(),
        dict_share_folder: $("#set-dict-folder").value.trim(),
        dict_share_name: $("#set-dict-name").value.trim() || "shared",
        llm_provider: $("#set-llm-provider").value,
        llm_auto_refine: $("#set-llm-auto").checked,
        llm_protect_terms: $("#set-llm-protect").checked,
        use_left_context: $("#set-left-context").checked,
        llm_refine_mode: ($('input[name="llm_refine_mode"]:checked') || {}).value || "restructure",
        llm_model: $("#set-llm-model").value.trim(),
        llm_api_key: $("#set-llm-key").value.trim(),
        ...extra,
      });
    if ($("#set-llm-key").value.trim()) {
      // 保存したら欄は空に戻す（キーを画面に残さない）
      $("#set-llm-key").value = "";
      llmKeySet[$("#set-llm-provider").value] = true;
      renderLlmFields();
    }
    const curExt = $("#set-ext-dicts").value;
    if (curExt !== lastExtDictsVal) {
      lastExtDictsVal = curExt;
      if (Array.isArray(res.external_dict_statuses)) {
        renderExternalDictStatuses(res.external_dict_statuses);
      } else {
        api("/api/external_dict/reload", {})
          .then((r) => renderExternalDictStatuses(r.statuses || []))
          .catch(() => {});
      }
    }
    if (!quiet) toast("設定を保存しました（すぐに反映されます）");
    loadHeader();
  }
  // 設定は、変えたらすぐ保存する（「保存」ボタンの押し忘れで戻らないように）
  let settingsTimer = null;
  var settingsLoading = false;   // var: 先に呼ばれても使えるように
  function noteSaved(text, err = false) {
    const el = $("#settings-saved-note");
    el.textContent = text;
    el.classList.toggle("err-text", err);
    if (!err) setTimeout(() => { if (el.textContent === text) el.textContent = "変えるとすぐに保存されます"; }, 2500);
  }
  $("#set-mic-gain").addEventListener("input", () => {
    const v = Math.round(Number($("#set-mic-gain").value || 0));
    $("#set-mic-gain-val").textContent = `${v > 0 ? "+" : ""}${v} dB`;
  });
  $("#view-settings").addEventListener("change", (e) => {
    if (settingsLoading) return;
    if (e.target.name === "hotkey_mode") {
      $("#double-tap-row").hidden = e.target.value !== "hold";
    }
    // 「文末の「。」をつけない」がオンなら、チャットアプリだけの設定は意味がないので出さない
    if (e.target.id === "set-strip-period") $("#app-rules-row").hidden = e.target.checked;
    // サーバーの一覧・名前・アドレス・モデル切替の欄は、それぞれ自分で通信している
    if (e.target.closest("#found-servers") || e.target.closest("#server-model-box") || e.target.id === "set-servers") return;
    // 同期フォルダを選んだのに、置く場所がまだ空なら、決まるまで待つ
    if (dictShareValue() === "folder" && !$("#set-dict-folder").value.trim()) {
      noteSaved("置くフォルダを選ぶと保存します");
      return;
    }
    clearTimeout(settingsTimer);
    settingsTimer = setTimeout(async () => {
      try {
        await saveSettings(true);
        noteSaved("✓ 保存しました");
        if (e.target.name === "rec_place") setTimeout(loadHeader, 600);
      } catch (err) {
        noteSaved(`保存できませんでした: ${err.message}`, true);
        toast(err.message, "err");
      }
    }, 300);
  });

  // 使い方ページ用: 設定のキー名を読みやすい名前にする
  function friendlyKey(name) {
    const map = {
      ralt: "右Alt", lalt: "左Alt", alt: "Alt", rctrl: "右Ctrl", lctrl: "左Ctrl", ctrl: "Ctrl",
      rshift: "右Shift", lshift: "左Shift", rwin: "右Win", lwin: "左Win", capslock: "CapsLock",
      "vk:0xf3": "半角/全角", "vk:0xf4": "半角/全角",
      mouse_x1: "マウスの戻るボタン", mouse_x2: "マウスの進むボタン", mouse_middle: "ホイールクリック",
    };
    const k = String(name || "").toLowerCase();
    return map[k] || String(name || "").toUpperCase();
  }

  function esc(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  }

  // Initial load + live polling every 3s for history/candidates
  const initialTab = (location.hash || "#history").replace("#", "");
  if (initialTab === "update") {
    openUpdateSection();
    loadState();
  } else {
    switchTab(["history", "candidates", "dict", "settings", "help"].includes(initialTab) ? initialTab : "history");
    if (!["history", "candidates", "help"].includes(initialTab)) loadHeader();   // 上の表示（接続・候補の数）
  }
  setInterval(() => {
    if (document.hidden || pollInFlightCount > 0) return;
    if (!$("#view-history").hidden || !$("#view-candidates").hidden) {
      loadState();
    } else {
      loadHeader();   // 設定などを開いているあいだも、上の表示は新しくする（入力中の欄は書き換えない）
    }
  }, 3000);
})();
