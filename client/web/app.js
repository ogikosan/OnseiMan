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
      ? { method: "GET" }
      : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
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

  // 使い方ページのカプセルの絵を、ライト／ダークに合わせる
  function applyHelpImages() {
    const t = document.documentElement.dataset.theme;
    const dark = t ? t === "dark" : window.matchMedia("(prefers-color-scheme: dark)").matches;
    $$("img[data-dark]").forEach((im) => {
      if (!im.dataset.light) im.dataset.light = im.getAttribute("src");
      im.src = dark ? im.dataset.dark : im.dataset.light;
    });
  }
  applyHelpImages();

  $$('input[name="rec_place"]').forEach((r) => r.addEventListener("change", () => {
    $("#server-fields").hidden = r.value !== "server" || !r.checked;
    syncLlmServerUi();
    // 「別のパソコン」を選んだら、ボタンを押さなくても探し始める
    if (r.value === "server" && r.checked && !foundServers.length) findServers();
  }));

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
      const kind = s.saved ? "" : s.ready ? (/(cuda|coreml|metal|gpu)/i.test(s.provider || "") ? " ・ GPU" : " ・ CPU") : " ・ 準備中（データを読み込み中）";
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
        <small>${esc([roleNote.replace(/ ・ $/, ""), s.via, kind.replace(/^ ・ /, ""), aiTag.replace(/^ ・ /, ""), speed.replace(/^ ・ /, ""), `${/^100\./.test(ipOf(s.url)) ? "Tailscale" : "家のネットワーク"} ${ipOf(s.url)}`].filter(Boolean).join(" ・ "))}</small></span>
        ${role}<span class="srv-edit" aria-hidden="true">✎</span>`;
      const roleBtn = row.querySelector("button.srv-role");
      if (roleBtn) roleBtn.addEventListener("click", (e) => {
        e.preventDefault();
        preferredServer = s.url;
        renderFound(foundServers);
        syncLlmServerUi();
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
        if (e.target.checked) lines = [...lines, s.url];
        $("#set-servers").value = lines.join("\n");
        if (!e.target.checked && preferredServer === s.url) preferredServer = "";
        renderFound(foundServers);
        syncLlmServerUi();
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
      // 同じパソコンが 2 つの行き方（Tailscale と家のネットワーク）で登録されていたら、1 つにまとめる
      let lines = serverLines();
      let mergedCount = 0;
      for (const s of list) {
        const dup = (s.aliases || []).filter((a) => lines.includes(a));
        if (!dup.length) continue;
        mergedCount += dup.length;
        lines = lines.map((u) => (dup.includes(u) ? s.url : u));
        for (const a of dup) {
          if (preferredServer === a) preferredServer = s.url;
          if (serverNames[a] && !serverNames[s.url]) serverNames[s.url] = serverNames[a];
          if (userNamed.has(a)) userNamed.add(s.url);
        }
      }
      lines = lines.filter((u, i) => lines.indexOf(u) === i);
      // 見つかったもの（準備できているもの）は自動で使う
      for (const s of list) if (s.ready && !lines.includes(s.url)) lines.push(s.url);
      for (const s of list) if (!serverNames[s.url]) serverNames[s.url] = s.name;
      for (const s of list) {
        serverInfo[s.url] = {
          ...(serverInfo[s.url] || {}),
          name: s.name,
          provider: s.provider,
          version: s.version,
          ai_available: !!s.ai_available,
          ai_model: s.ai_model || "",
        };
      }
      if (!preferredServer || !lines.includes(preferredServer)) {
        // GPU で聞き取るパソコン（聞き間違いが少ない）を先に。同じなら返事の速いほう
        const fastest = list.filter((s) => s.ready)
          .sort((a, b) => ((a.engine === "haas") ? 0 : 1) - ((b.engine === "haas") ? 0 : 1) || (a.ms || 0) - (b.ms || 0))[0];
        preferredServer = fastest ? fastest.url : "";
      }
      $("#set-servers").value = lines.join("\n");
      renderFound(list);
      syncLlmServerUi();
      if (!list.length) {
        st.textContent = "見つかりませんでした。相手のパソコンの準備がまだなら、下の「準備のしかた」を見てください";
        $("#server-guide").open = true;
      } else if (!list.some((s) => s.ready)) {
        st.textContent = "見つかりましたが、まだ準備中です（データを読み込み中）。少し待ってから、もう一度さがしてください";
      } else {
        const names = list.filter((s) => s.ready).map((s) => serverNames[s.url] || s.name).join("、");
        const main = serverNames[preferredServer] || "";
        st.textContent = `${names} を見つけて、使うように設定しました` + (main && list.length > 1 ? `。いつもは「${main}」を使います` : "") +
          (mergedCount ? "（同じパソコンが 2 つの行き方で登録されていたので、1 つにまとめました）" : "");
        await autoSaveServers("");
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
  });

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

  // トレイのメニューから押されて、窓が前に出たとき: 頼まれたタブに切り替える
  async function checkUiRequest() {
    try {
      const r = await api("/api/ui-request");
      if (r.tab) switchTab(r.tab);
    } catch {}
  }
  window.addEventListener("focus", checkUiRequest);
  document.addEventListener("visibilitychange", () => { if (!document.hidden) checkUiRequest(); });

  // ---- 新しい版のお知らせ ----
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
    const ok = await askConfirm(
      `${v} に更新します`,
      "OnseiMan をいったん終了して新しくし、起動し直します。\n設定・辞書・履歴はそのまま残ります。前の版は backup フォルダに残ります。",
      "更新する", "やめる");
    if (!ok) return;
    try {
      await api("/api/update/run", {});
      $("#btn-update-run").disabled = true;
      $("#btn-ver-run").disabled = true;
      $("#ver-status").textContent = "更新しています。まもなく起動し直します…";
      toast("更新を始めました。まもなく OnseiMan が起動し直します");
    } catch (e) { toast(e.message, "err"); }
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
  $("#ver-btn").addEventListener("click", () => {
    switchTab("settings");
    showSettingsSection("update");
    const card = $("#ver-card");
    setTimeout(() => {
      card.scrollIntoView({ behavior: "smooth", block: "center" });
      card.classList.remove("flash");
      void card.offsetWidth;
      card.classList.add("flash");
    }, 50);
  });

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
    if (tab === "history" || tab === "candidates" || tab === "help") loadState();
    history.replaceState(null, "", `#${tab}`);
  }
  $$("nav .seg-btn").forEach((b) => b.addEventListener("click", () => switchTab(b.dataset.tab)));

  // ---- State / History / Candidates ----
  // 上の表示（接続・録音キー・候補の数・お知らせ）
  // この画面を読み込んだときの OnseiMan の版。起動し直して版が変わっていたら、画面を読み直す
  // （開きっぱなしの古い画面のままだと、新しい版の仕組みとかみ合わずにボタンが空振りする）
  let pageVersion = "";
  function reloadIfVersionChanged(v) {
    if (!v) return;
    if (!pageVersion) { pageVersion = v; return; }
    if (v !== pageVersion) location.reload();
  }
  function renderHeader(st) {
    reloadIfVersionChanged(st.version);
    $("#hdr-backend").textContent = st.server_name && String(st.backend || "").startsWith("LAN")
      ? `${st.server_name} で認識` : friendlyStatus(st.backend);
    $("#conn").title = st.backend ? `くわしく: ${st.backend}` : "";
    $("#conn").dataset.state = (st.backend || "").startsWith("LAN") ? "ok" : "local";
    $("#hdr-hotkey").textContent = friendlyKey(st.hotkey || "ralt") + (st.hotkey_extra ? ` / ${friendlyKey(st.hotkey_extra)}` : "");
    $$(".help-hk").forEach((k) => { k.textContent = friendlyKey(st.hotkey || "ralt"); });
    const cc = $("#cand-count");
    cc.textContent = String((st.candidates || []).length);
    cc.classList.toggle("has-items", (st.candidates || []).length > 0);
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
    try { renderHeader(await api("/api/state")); } catch (e) { console.error(e); }
  }
  // 3 秒ごとに取りに行くが、中身が前回と同じなら描き直さない（大きな画面だと、描き直しが重い）
  let lastListSig = "";
  async function loadState(force = false) {
    try {
      state = await api("/api/state");
      if (!themeLoadedFromServer && (state.ui_theme === "dark" || state.ui_theme === "light")) {
        themeLoadedFromServer = true;
        document.documentElement.dataset.theme = state.ui_theme;
        try { localStorage.setItem("onseiman.theme", state.ui_theme); } catch {}
        applyHelpImages();
      }
      renderHeader(state);
      renderStats(state.stats || {});
      const sig = JSON.stringify([state.history, state.candidates, state.dismissed]);
      if (force || sig !== lastListSig) {
        lastListSig = sig;
        renderHistory();
        renderCandidates();
      }
    } catch (e) {
      console.error(e);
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
    if (!s.count) { row.hidden = true; return; }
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

  function renderHistory() {
    const q = ($("#hist-search").value || "").trim().toLowerCase();
    const list = $("#hist-list");
    list.innerHTML = "";
    const filtered = state.history.map((h, i) => ({ ...h, _idx: i }))
      .filter((h) => !q || h.text.toLowerCase().includes(q) || h.raw_text.toLowerCase().includes(q));
    if (!filtered.length) {
      list.innerHTML = '<div class="empty">認識履歴はまだありません</div>';
      return;
    }
    for (const h of filtered) {
      const div = document.createElement("div");
      div.className = "hist-item" + (h._idx === selectedIdx ? " selected" : "");
      div.innerHTML = `
        <div class="hist-meta">
          ${h.has_audio ? `<button type="button" class="play-btn" data-audio="${esc(h.audio)}" title="録音を聞く">▶</button>` : ""}
          <span>${esc(h.timestamp)}</span>
          ${h.failed ? "" : `<span class="tag" title="${esc(h.backend)}">${esc(friendlyBackend(h.backend))} · ${secs(h.elapsed_ms)}</span>`}
        </div>
        ${h.failed
          ? `<div class="hist-failed"><span>${esc(h.failed)}</span>${h.has_audio ? '<button type="button" class="btn sm retry-btn">再試行</button>' : ""}</div>`
          : `<div class="hist-text">${esc(h.text)}</div>`}`;
      const pb = div.querySelector(".play-btn");
      if (pb) {
        pb.addEventListener("click", (ev) => { ev.stopPropagation(); togglePlay(h.audio); });
        pb.addEventListener("dblclick", (ev) => ev.stopPropagation());
      }
      const rb = div.querySelector(".retry-btn");
      if (rb) rb.addEventListener("click", (ev) => { ev.stopPropagation(); retryEntry(h); });
      div.addEventListener("click", () => selectHistory(h._idx));
      div.addEventListener("dblclick", () => { selectHistory(h._idx); copyCurrent(); });
      list.appendChild(div);
    }
    if (selectedIdx === -1 && filtered.length) selectHistory(filtered[0]._idx);
    syncPlayButtons();
  }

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
    $$(".hist-item").forEach((el, i) => {
      // re-sync selection highlight simply
    });
    renderHistoryHighlight();
  }

  function renderHistoryHighlight() {
    const q = ($("#hist-search").value || "").trim().toLowerCase();
    const filtered = state.history.map((h, i) => ({ ...h, _idx: i }))
      .filter((h) => !q || h.text.toLowerCase().includes(q) || h.raw_text.toLowerCase().includes(q));
    const nodes = $$("#hist-list .hist-item");
    filtered.forEach((h, i) => {
      if (nodes[i]) nodes[i].classList.toggle("selected", h._idx === selectedIdx);
    });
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

  $("#hist-search").addEventListener("input", renderHistory);
  $("#btn-refresh").addEventListener("click", () => loadState().then(() => toast("更新しました")));
  $("#btn-cand-refresh").addEventListener("click", () => loadState().then(() => toast("更新しました")));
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
          changed();
        };
        txt.addEventListener("blur", commitSrc);
        txt.addEventListener("keydown", (e) => {
          if (e.key === "Enter") { e.preventDefault(); txt.blur(); }
          if (e.key === "Escape") { txt.textContent = src; txt.blur(); }
        });
        chip.querySelector("button").addEventListener("click", () => {
          delete dictData.replacements[src];
          changed();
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
        changed(true);
      });
      add.addEventListener("blur", async () => {
        if (confirmOpen()) return;   // 確認の窓が開いて欄から外れただけ（Enter の側で聞いている）
        const v = add.value.trim();
        if (v && (await okToReplace(v, dst))) { add.value = ""; dictData.replacements[v] = dst; changed(); }
      });
      srcBox.appendChild(add);

      const dstIn = row.querySelector(".rep-dst");
      const commitDst = () => {
        const v = dstIn.value.trim();
        if (v === dst) return;
        if (!v) { dstIn.value = dst; return; }
        for (const s of groups.get(dst)) dictData.replacements[s] = v;
        dictData.hotwords = (dictData.hotwords || []).map((w) => (w === dst ? v : w));
        changed();
      };
      dstIn.addEventListener("blur", commitDst);
      dstIn.addEventListener("keydown", (e) => {
        if (e.key === "Enter") dstIn.blur();
        if (e.key === "Escape") { dstIn.value = dst; dstIn.blur(); }
      });
      row.querySelector(".icon-x").addEventListener("click", () => {
        for (const s of groups.get(dst)) delete dictData.replacements[s];
        dictData.hotwords = (dictData.hotwords || []).filter((w) => w !== dst);
        changed();
      });
      list.appendChild(row);
    }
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
  function changed(refocusAdd) {
    const focusDst = refocusAdd ? document.activeElement?.closest(".rep-row")?.querySelector(".rep-dst")?.value : null;
    renderDict();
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
        changed();
      };
      k.addEventListener("blur", commit);
      b.addEventListener("blur", commit);
      k.addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.isComposing) k.blur(); });
      row.querySelector(".icon-x").addEventListener("click", () => {
        delete dictData.snippets[key];
        changed();
      });
      list.appendChild(row);
    }
  }

  function renderDict() {
    renderReplacements();
    renderSnippets();
    updatePreview();

    // Hotwords
    renderChips("#hot-chips", dictData.hotwords, (w) => {
      dictData.hotwords = dictData.hotwords.filter((x) => x !== w);
      changed();
    });

    // Fillers
    renderChips("#fil-chips", dictData.fillers, (w) => {
      dictData.fillers = dictData.fillers.filter((x) => x !== w);
      changed();
    });

    // Builtin
    const stbody = $("#std-tbody");
    stbody.innerHTML = "";
    const offSet = new Set(dictData.builtin_off || []);
    for (const [src, dst] of Object.entries(dictData.builtin_terms || {})) {
      const tr = document.createElement("tr");
      const checked = !offSet.has(src);
      tr.innerHTML = `<td>${esc(src)}</td><td>${esc(dst)}</td><td>
        <label class="switch"><input type="checkbox" ${checked ? "checked" : ""}><span class="track"></span></label>
      </td>`;
      tr.querySelector("input").addEventListener("change", (e) => {
        if (e.target.checked) offSet.delete(src); else offSet.add(src);
        dictData.builtin_off = Array.from(offSet);
        changed();
      });
      stbody.appendChild(tr);
    }
  }

  function renderChips(sel, arr, onRemove) {
    const box = $(sel);
    box.innerHTML = "";
    for (const w of arr) {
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
    changed();
    $("#rep-dst").focus();
  });
  $("#btn-hot-add").addEventListener("click", () => {
    const w = $("#hot-in").value.trim();
    if (!w) return;
    if (!dictData.hotwords.includes(w)) dictData.hotwords.push(w);
    $("#hot-in").value = "";
    changed();
  });
  $("#btn-fil-add").addEventListener("click", () => {
    const w = $("#fil-in").value.trim();
    if (!w) return;
    if (!dictData.fillers.includes(w)) dictData.fillers.push(w);
    $("#fil-in").value = "";
    changed();
  });
  $("#btn-fil-reset").addEventListener("click", () => {
    dictData.fillers = [...(dictData.default_fillers || [])];
    changed();
  });
  $("#btn-snip-add").addEventListener("click", () => {
    const k = $("#snip-key").value.trim();
    const b = $("#snip-body").value;
    if (!k || !b.trim()) return toast("合言葉と、入れる文の両方を入れてください", "err");
    dictData.snippets = { ...(dictData.snippets || {}), [k]: b };
    $("#snip-key").value = "";
    $("#snip-body").value = "";
    changed();
    $("#snip-key").focus();
  });
  $("#snip-key").addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.isComposing) $("#snip-body").focus(); });
  $("#rep-test-in").addEventListener("input", updatePreview);
  $("#rep-filter").addEventListener("input", renderReplacements);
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
    $$('input[name="rec_place"]').forEach((r) => { r.checked = r.value === (s.recognition_place || "local"); });
    $("#server-fields").hidden = (s.recognition_place || "local") !== "server";
    $("#set-local-fb").checked = !!s.local_fallback;
    $$('input[name="dict_share"]').forEach((r) => { r.checked = r.value === (s.dict_share || ""); });
    $("#set-dict-folder").value = s.dict_share_folder || "";
    $("#set-dict-name").value = s.dict_share_name || "shared";
    $("#dict-folder-fields").hidden = (s.dict_share || "") !== "folder";
    loadDictSync();
    llmProviders = s.llm_providers || {};
    llmKeySet = s.llm_key_set || {};
    llmKeyManualOpen = false;
    $("#set-llm-provider").value = s.llm_provider || "";
    $("#set-llm-url").value = s.llm_base_url || "";
    $("#set-llm-model").value = s.llm_model || "";
    const kaSel = $("#set-llm-keep-alive");
    const ka = (s.llm_keep_alive !== undefined && s.llm_keep_alive !== null) ? String(s.llm_keep_alive) : "30m";
    if (![...kaSel.options].some((o) => o.value === ka)) {
      const opt = document.createElement("option");
      opt.value = ka;
      opt.textContent = ka;
      kaSel.appendChild(opt);
    }
    kaSel.value = ka;
    $("#set-llm-auto").checked = !!s.llm_auto_refine;
    $("#set-llm-key").value = "";
    renderLlmFields();
  }

  // ---- AI で整える ----
  let llmProviders = {};
  let llmKeySet = {};
  let llmKeyManualOpen = false;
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

  function updateLlmKeyVisibility(own, noKeyProvider, has) {
    const showKey = !noKeyProvider && (!own || has || llmKeyManualOpen);
    $("#llm-key-wrap").hidden = !showKey;
    $("#btn-llm-key-toggle").hidden = !(own && !has && !llmKeyManualOpen);
  }
  function updateActiveModelChip() {
    const cur = $("#set-llm-model").value.trim();
    for (const chip of $$("#llm-model-chips .model-chip")) {
      chip.classList.toggle("active", chip.dataset.model === cur);
    }
  }
  $("#btn-llm-key-toggle").addEventListener("click", () => {
    llmKeyManualOpen = true;
    const p = $("#set-llm-provider").value;
    updateLlmKeyVisibility(p === "ollama", p === "chatgpt" || p === "server", !!llmKeySet[p]);
    $("#set-llm-key").focus();
  });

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
    const hintBox = $("#llm-server-hint");
    if (hintBox) {
      const showHint = $("#set-llm-provider").value === "ollama" && meta.aiAvailable;
      hintBox.hidden = !showHint;
      if (showHint) {
        $("#llm-server-hint-title").textContent =
          `✓ ${meta.aiName} の認識サーバーで AI（${meta.aiModel || "設定済み"}）が使えます`;
        $("#btn-switch-server-ai").textContent = `${meta.aiName} の AI に切り替える`;
      }
    }
  }
  async function switchToServerAi(srv = null) {
    let labelName = primaryServerMeta().aiName;
    if (srv) {
      const lines = serverLines();
      const targets = [srv.url, ...(srv.aliases || [])].map(normUrl).filter(Boolean);
      const existingUrl = lines.find((u) => targets.includes(normUrl(u)));
      const chosenUrl = existingUrl || srv.url;
      labelName = findServerNameByUrl(chosenUrl) || srv.name || ipOf(chosenUrl);
      if (!existingUrl) {
        $("#set-servers").value = [...lines, chosenUrl].join("\n");
        if (!findServerNameByUrl(chosenUrl) && srv.name) {
          serverNames[chosenUrl] = srv.name;
        }
      }
      preferredServer = chosenUrl;
      serverInfo[chosenUrl] = {
        ...(findServerInfoByUrl(chosenUrl) || {}),
        name: srv.name || labelName,
        ai_available: true,
        ai_model: ((srv.models || [])[0]) || "",
      };
      $('input[name="rec_place"][value="server"]').checked = true;
      $("#server-fields").hidden = false;
      const searched = foundServers.filter((s) => !s.saved);
      if (existingUrl) {
        renderFound(searched.length ? searched : savedAsFound());
      } else if (searched.length) {
        renderFound([...searched, {
          url: chosenUrl,
          name: labelName,
          via: srv.via || "",
          ready: true,
          provider: "",
          ms: srv.ms || 0,
          ai_available: true,
          ai_model: ((srv.models || [])[0]) || "",
        }]);
      } else {
        renderFound(savedAsFound());
      }
    } else {
      const meta = primaryServerMeta();
      if (meta.aiTarget && meta.aiTarget !== meta.target) {
        preferredServer = meta.aiTarget;
        const searched = foundServers.filter((s) => !s.saved);
        renderFound(searched.length ? searched : savedAsFound());
      }
    }
    $("#set-llm-provider").value = "server";
    foundLlmServers = [];
    $("#found-llm-servers").innerHTML = "";
    renderLlmFields();
    try {
      await saveSettings(true);
      toast(`✓ ${labelName} の AI（認識サーバー経由・安全）に切り替えました`);
      setTimeout(loadHeader, 400);
    } catch (e) {
      toast(e.message, "err");
    }
  }
  $("#btn-switch-server-ai").addEventListener("click", () => switchToServerAi(null));

  function renderLlmFields() {
    const p = $("#set-llm-provider").value;
    const info = llmProviders[p] || {};
    const own = p === "ollama";
    const isChatgpt = p === "chatgpt";
    const isServer = p === "server";
    $("#llm-intro").textContent = isServer
      ? "話した文を、認識役のパソコン（Mac 等）のサーバー内部にある AI で整えます。音声も文字も外部の会社に送られず、Ollama の外部公開も不要です。"
      : own
        ? "話した文を、指定した AI サーバー（Ollama 等）に送って整えます。外部の会社には送信されません。"
        : "話した文を外部の AI サーバーに送って、句読点や誤変換・言い直しを整えます。送るのは文字だけで、音声は送りません。";
    $("#llm-fields").hidden = !p;
    $("#llm-server-row").hidden = !isServer;
    $("#llm-server-note").hidden = !isServer;
    $("#llm-chatgpt-row").hidden = !isChatgpt;
    $("#llm-chatgpt-note").hidden = !isChatgpt;
    $("#llm-local-wrap").hidden = !own;
    $("#llm-model-row").hidden = isServer;
    $("#llm-keepalive-row").hidden = !own;
    $("#llm-keepalive-note").hidden = !own;
    syncLlmServerUi();
    if (isChatgpt) {
      refreshChatgptStatus();
    }
    const has = !!llmKeySet[p];
    updateLlmKeyVisibility(own, isChatgpt || isServer, has);
    $("#set-llm-key").placeholder = has ? "保存してあります（変えるときだけ貼り付け）" : (own ? "いらなければ空のまま" : "ここに貼り付け");
    $("#btn-llm-key-clear").hidden = !has;
    const note = $("#llm-key-note");
    note.textContent = "";
    if (info.key_url) {
      note.append("API キーは ");
      const a = document.createElement("a");
      a.href = info.key_url; a.target = "_blank"; a.rel = "noopener"; a.textContent = "ここ";
      note.append(a, " で作れます（使った分だけ料金がかかります）。キーは、このパソコンでしか読めない形で保存します");
    } else if (own) {
      note.textContent = "認証が必要なローカル API / プロキシを使うときだけ入力してください";
    }
    $("#set-llm-model").placeholder = info.model || (own ? "例: gemma4:e4b" : "");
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

  let foundLlmServers = [];
  let findingLlm = false;

  async function applySelectedLlmServer(srv, { save = true, announce = true } = {}) {
    $("#set-llm-url").value = srv.url;
    const models = srv.models || [];
    if (models.length > 0) {
      const cur = $("#set-llm-model").value.trim();
      if (!cur || !models.includes(cur)) {
        $("#set-llm-model").value = models[0];
      }
    }
    renderLlmModelOptions(models);
    const st = $("#llm-test-status");
    st.textContent = "設定した AI に通信できるか確認します";
    st.classList.remove("err-text", "ok-text");
    renderFoundLlm(foundLlmServers);
    if (save) {
      try {
        await saveSettings(true);
        if (announce) toast(`✓ ${srv.name}（${srv.label}）を設定しました`);
      } catch (e) {
        toast(e.message, "err");
      }
    }
  }

  function renderFoundLlm(list) {
    foundLlmServers = list;
    const box = $("#found-llm-servers");
    box.innerHTML = "";
    const curUrl = normUrl($("#set-llm-url").value);
    for (const s of list) {
      const row = document.createElement("label");
      row.className = "found-item";
      const isServerAi = s.kind === "onseiman_server";
      const selected = !isServerAi && curUrl !== "" && curUrl === normUrl(s.url);
      const models = s.models || [];
      const modelNote = models.length === 0
        ? (isServerAi ? "モデル設定済み" : "モデル未読み込み")
        : models.length === 1
          ? `モデル: ${models[0]}`
          : `モデル: ${models[0]} ほか ${models.length - 1} 個`;
      const addrLabel = `${s.via || ""} ${String(s.url || "").replace(/^https?:\/\//, "")}`.trim();
      const meta = [modelNote, `返事 ${Number(s.ms) || 0}ms`, addrLabel].filter(Boolean).join(" ・ ");
      const badge = isServerAi
        ? '<span class="srv-role main">安全・おすすめ</span>'
        : selected
          ? '<span class="srv-role main">使用中</span>'
          : '<span class="srv-role sub">これを使う</span>';
      row.innerHTML = `<input type="radio" name="llm_found_srv" ${selected ? "checked" : ""}>
        <span class="srv-info"><b class="found-title">${esc(s.name)}（${esc(s.label)}）</b>
        <small>${esc(meta)}</small></span>
        ${badge}`;
      row.querySelector("input").addEventListener("change", () => {
        if (isServerAi) {
          switchToServerAi(s);
        } else {
          applySelectedLlmServer(s);
        }
      });
      box.appendChild(row);
    }
  }

  async function findLlmServers() {
    if (findingLlm) return;
    findingLlm = true;
    const btn = $("#btn-find-llm");
    const st = $("#llm-find-status");
    btn.disabled = true;
    st.textContent = "さがしています…（数秒かかります）";
    try {
      const r = await api("/api/llm/find_servers", {});
      const list = r.servers || [];
      renderFoundLlm(list);
      if (!list.length) {
        st.textContent = "見つかりませんでした。Ollama 等が動いているか（別 PC なら外部接続許可）を確かめるか、下の「AI のアドレス」を直接入力してください";
      } else if (list.some((s) => s.kind === "onseiman_server")) {
        st.textContent = `${list.length} 台見つかりました。「認識サーバーの AI・安全」をクリックすると安全に切り替えられます`;
      } else {
        st.textContent = `${list.length} 台見つかりました。信頼できる自分のサーバーを選んでクリックしてください`;
      }
    } catch (e) {
      st.textContent = "さがせませんでした: " + e.message;
    } finally {
      findingLlm = false;
      btn.disabled = false;
    }
  }
  $("#btn-find-llm").addEventListener("click", findLlmServers);
  $("#set-llm-url").addEventListener("input", () => {
    if (foundLlmServers.length) renderFoundLlm(foundLlmServers);
  });

  function llmBody() {
    return {
      provider: $("#set-llm-provider").value,
      model: $("#set-llm-model").value.trim(),
      base_url: $("#set-llm-url").value.trim(),
      api_key: $("#set-llm-key").value.trim(),
      keep_alive: $("#set-llm-keep-alive").value,
    };
  }
  $("#set-llm-provider").addEventListener("change", () => {
    llmKeyManualOpen = false;
    $("#set-llm-model").value = "";   // 頼む先を変えたら、その AI のはじめのモデルにする
    $("#llm-model-list").innerHTML = "";
    foundLlmServers = [];
    $("#found-llm-servers").innerHTML = "";
    $("#llm-find-status").textContent = "ボタンを押したときだけ、認識サーバーの AI・このパソコン・家のネットワーク・Tailscale から探します（自動接続はしません）";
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
      const meta = primaryServerMeta();
      if (provider === "ollama" && meta.aiAvailable) {
        st.textContent = `${err.message}（${meta.aiName} の認識サーバーの AI が安全に使えます。上の「${meta.aiName} の AI に切り替える」を押してください）`;
      } else {
        st.textContent = err.message;
      }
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
      const s = await api("/api/settings");
      if ((s[field] || "") !== (before || "")) { loadSettings(); return; }
    }
    loadSettings();
  }
  $("#btn-cap-hk2").addEventListener("click", async () => {
    const before = (await api("/api/settings")).hotkey_extra;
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
    await api("/api/settings", {
        hotkey_mode: modeEl ? modeEl.value : "toggle",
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
        local_fallback: $("#set-local-fb").checked,
        dict_share: dictShareValue(),
        dict_share_folder: $("#set-dict-folder").value.trim(),
        dict_share_name: $("#set-dict-name").value.trim() || "shared",
        llm_provider: $("#set-llm-provider").value,
        llm_auto_refine: $("#set-llm-auto").checked,
        llm_base_url: $("#set-llm-url").value.trim(),
        llm_model: $("#set-llm-model").value.trim(),
        llm_keep_alive: $("#set-llm-keep-alive").value,
        llm_api_key: $("#set-llm-key").value.trim(),
        ...extra,
      });
    if ($("#set-llm-key").value.trim()) {
      // 保存したら欄は空に戻す（キーを画面に残さない）
      $("#set-llm-key").value = "";
      llmKeySet[$("#set-llm-provider").value] = true;
      renderLlmFields();
    }
    if (!quiet) toast("設定を保存しました（すぐに反映されます）");
    loadState();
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
  $("#view-settings").addEventListener("change", (e) => {
    if (settingsLoading) return;
    // 「文末の「。」をつけない」がオンなら、チャットアプリだけの設定は意味がないので出さない
    if (e.target.id === "set-strip-period") $("#app-rules-row").hidden = e.target.checked;
    // サーバーの一覧・名前・アドレスの欄は、それぞれ自分で保存している
    if (e.target.closest("#found-servers") || e.target.closest("#found-llm-servers") || e.target.id === "set-servers") return;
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
  switchTab(["history", "candidates", "dict", "settings", "help"].includes(initialTab) ? initialTab : "history");
  if (!["history", "candidates", "help"].includes(initialTab)) loadState();   // 上の表示（接続・候補の数）
  setInterval(() => {
    if (document.hidden) return;
    if (!$("#view-history").hidden || !$("#view-candidates").hidden) {
      loadState();
    } else {
      loadHeader();   // 設定などを開いているあいだも、上の表示は新しくする（入力中の欄は書き換えない）
    }
  }, 3000);
})();
