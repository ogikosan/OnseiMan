// ---- 判断だけの関数（画面に触らない。cargo test から node で確かめる）ここから ----
const OnseiManLogic = (() => {
  // 本体と話せなかったときの知らせ（英語のエラー文をそのまま出さない）
  function apiFailureMessage({ offline = false, badReply = false, status = 0 } = {}) {
    if (offline) return "OnseiMan 本体とつながりません。OnseiMan が動いているか確かめてください";
    if (badReply) return `OnseiMan 本体からの返事を読めませんでした${status ? `（${status}）` : ""}。画面を開き直してください`;
    return `うまくいきませんでした${status ? `（${status}）` : ""}`;
  }
  // 進み具合の確認は、続けてこの回数失敗したらあきらめる
  const POLL_MAX_FAILS = 4;
  function shouldRetryPoll(failCount) {
    return failCount < POLL_MAX_FAILS;
  }
  // キーの読み取りの結果（本体の key_capture.result。来なければ "timeout"）→ [知らせ, 種類]
  function keyCaptureMessage(result) {
    switch (result) {
      case "saved": return ["キーを変えました", "ok"];
      case "same": return ["今と同じキーです", "ok"];
      case "canceled": return ["キーの変更をやめました", "ok"];
      case "invalid": return ["そのキーは使えません。別のキーで、もう一度押してください", "err"];
      case "save_failed": return ["キーを保存できませんでした。もう一度押してください", "err"];
      default: return ["時間切れです。もう一度押してください", "err"];
    }
  }
  const UPDATE_FAILED_DEFAULT = "更新できませんでした。前の版のまま動いています。";
  // 更新のあと本体とまたつながったとき、版を見て成否を決める（after が null ならつながっていない）
  function judgeUpdateResult(beforeVersion, after) {
    if (!after || !after.version) return { kind: "unknown", message: "" };
    if (beforeVersion && after.version === beforeVersion) {
      const notices = Array.isArray(after.notices) ? after.notices.map(String) : [];
      const msg = notices.find((n) => n.includes("更新")) || notices[0] || UPDATE_FAILED_DEFAULT;
      return { kind: "failed", message: msg };
    }
    return { kind: "done", message: "" };
  }
  // 置き換え元がこの長さ以下なら、ふだんの言葉まで変わってしまうので登録前に確かめる
  const SHORT_WORD_MAX = 3;
  function isShortWord(src) {
    return [...String(src || "")].length <= SHORT_WORD_MAX;
  }
  return { apiFailureMessage, shouldRetryPoll, POLL_MAX_FAILS, keyCaptureMessage, judgeUpdateResult, isShortWord };
})();
// ---- 判断だけの関数 ここまで ----

(() => {
  const $ = (s) => document.querySelector(s);
  const $$ = (s) => Array.from(document.querySelectorAll(s));
  const Logic = OnseiManLogic;

  let state = { history: [], candidates: [] };
  let selectedIdx = -1;
  let selectedKey = "";
  let detailDirty = false;
  let lastDetailSel = "";
  let dictData = { replacements: {}, snippets: {}, hotwords: [], fillers: [], default_fillers: [] };
  // 辞書の画面が読み込んだ（または最後に保存した）時点の内容。保存のとき、画面で変えたところを本体が見分けるのに使う
  let dictBase = null;
  let dictSaveChain = Promise.resolve();

  // 知らせは最大 3 つまで（続けて操作しても画面を覆わない）
  const MAX_TOASTS = 3;
  function pushToast(el) {
    const box = $("#toasts");
    box.appendChild(el);
    const all = box.querySelectorAll(".toast");
    for (let i = 0; i < all.length - MAX_TOASTS; i++) all[i].remove();
  }
  function toast(msg, kind = "ok", ms = null) {
    const el = document.createElement("div");
    el.className = `toast ${kind}`;
    // まちがいの知らせは読み切れるように、× で閉じるまで残す（数が増えたら古いものから消える）
    if (kind === "err" && ms === null) {
      el.classList.add("toast-action");
      const span = document.createElement("span");
      span.textContent = msg;
      const close = document.createElement("button");
      close.type = "button";
      close.className = "icon-x toast-close";
      close.textContent = "×";
      close.title = "閉じる";
      close.setAttribute("aria-label", "この知らせを閉じる");
      close.addEventListener("click", () => el.remove());
      el.append(span, close);
      pushToast(el);
      return;
    }
    const duration = ms ?? 2800;
    el.textContent = msg;
    pushToast(el);
    setTimeout(() => el.classList.add("is-leaving"), Math.max(0, duration - 220));
    setTimeout(() => el.remove(), duration);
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

  function bindModalBackdrop(dlg) {
    if (!dlg) return;
    dlg.addEventListener("click", (e) => {
      if (e.target === dlg && dlg.open) dlg.close();
    });
  }
  bindModalBackdrop($("#confirm-modal"));
  bindModalBackdrop($("#quick-modal"));

  // ボタンつきのお知らせ（「元に戻す」など）。少し長めに出す
  function toastAction(msg, label, onClick, ms = 6000) {
    const el = document.createElement("div");
    el.className = "toast ok toast-action toast-undo";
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
    // 「元に戻す」は直前の 1 件だけ出す（前の分は「消した候補」などから戻せる）
    $$("#toasts .toast-undo").forEach((old) => old.remove());
    pushToast(el);
    setTimeout(() => el.classList.add("is-leaving"), Math.max(0, ms - 220));
    setTimeout(() => el.remove(), ms);
  }

  async function api(path, body = null) {
    const opt = body === null
      ? { method: "GET", credentials: "same-origin" }
      : { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
    let res;
    try {
      res = await fetch(path, opt);
    } catch {
      // 本体が止まっている・起動し直している（ブラウザの「Failed to fetch」を出さない）
      const err = new Error(Logic.apiFailureMessage({ offline: true }));
      err.offline = true;
      throw err;
    }
    let data = null;
    try { data = await res.json(); } catch { data = null; }
    if (!data || typeof data !== "object") {
      throw new Error(Logic.apiFailureMessage({ badReply: true, status: res.status }));
    }
    if (!res.ok || data.ok === false) throw new Error(data.error || Logic.apiFailureMessage({ status: res.status }));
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
    updateLocalFbNote();
    if (isServer && !foundServers.length) renderFound(savedAsFound());
    if (isServer && !searchedOnce) findServers();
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
  // 「このパソコン」で選んでいる聞き取りの種類
  function selectedLocalModel() {
    return ($('input[name="local_model"]:checked') || {}).value || "haas-ja-v1.0";
  }
  // 選んでいる聞き取りのデータを、このパソコンに用意する
  async function startLocalSetup() {
    try {
      await api("/api/local/setup", { model: selectedLocalModel() });
      pollLocalSetup();
    } catch (e) { toast(e.message, "err"); }
  }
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
        el.textContent = "✓ 使えます";
        el.classList.add("ok-text");
      } else {
        el.textContent = "まだ入っていません（下のボタンから用意できます）";
      }
    };
    applyBadge("#local-model-st-haas", "haas-ja-v1.0");
    applyBadge("#local-model-st-cohere", "cohere-transcribe-2.0");

    const sel = selectedLocalModel();
    const selMeta = findMeta(sel);
    const row = $("#local-model-setup-row");
    const btn = $("#btn-local-model-setup");
    const stEl = $("#local-model-setup-status");
    if (!row || !btn || !stEl) return;
    stEl.classList.remove("err-text", "ok-text");

    updateLocalFbNote();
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
        stEl.textContent = "選んだだけでは使えません。ボタンを押すと、このパソコンに聞き取りのデータを用意します";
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
  // 予備（このパソコン）に切り替えたくても、データが無いときに知らせる
  function updateLocalFbNote() {
    const note = $("#local-fb-note");
    if (!note) return;
    const isServer = (($('input[name="rec_place"]:checked') || {}).value || "local") === "server";
    const sel = selectedLocalModel();
    const m = localModels.find((x) => x.id === sel);
    const running = !!(lastLocalSetup && lastLocalSetup.running);
    note.hidden = !(isServer && $("#set-local-fb").checked && m && !m.ready);
    const btn = $("#btn-local-fb-setup");
    btn.disabled = running;
    btn.textContent = running
      ? `用意しています…${lastLocalSetup.total ? ` (${Math.min(100, Math.round((lastLocalSetup.done * 100) / lastLocalSetup.total))}%)` : ""}`
      : `このパソコンにも用意する（${(m && m.size_label) || "約 0.66 GB"}）`;
  }
  $("#set-local-fb").addEventListener("change", updateLocalFbNote);
  $("#btn-local-fb-setup").addEventListener("click", startLocalSetup);
  let localSetupFails = 0;
  async function pollLocalSetup() {
    clearTimeout(localSetupTimer);
    try {
      const r = await api("/api/local/setup");
      localSetupFails = 0;
      const wasRunning = !!(lastLocalSetup && lastLocalSetup.running);
      renderLocalModels(r.local_models, r.setup);
      if (r.setup && r.setup.running) {
        localSetupTimer = setTimeout(pollLocalSetup, 600);
      } else if (wasRunning && r.setup && !r.setup.error) {
        toast(`${r.setup.label || "用意できました"}`);
        loadHeader();
      }
    } catch (e) {
      // 1 回の失敗で止めず、少し間をあけて確かめ直す
      localSetupFails += 1;
      if (Logic.shouldRetryPoll(localSetupFails)) {
        localSetupTimer = setTimeout(pollLocalSetup, 800 * localSetupFails);
        return;
      }
      localSetupFails = 0;
      // あきらめるときは「用意しています…」のままにせず、ボタンを押せるように戻して理由を出す
      if (lastLocalSetup && lastLocalSetup.running) {
        lastLocalSetup = { ...lastLocalSetup, running: false, error: `進み具合を確かめられませんでした（${e.message}）` };
        renderLocalModels(localModels, lastLocalSetup);
        toast(`用意の進み具合を確かめられませんでした。${e.message}`, "err");
      }
    }
  }
  $$('input[name="local_model"]').forEach((r) => r.addEventListener("change", () => {
    renderLocalModels(localModels, lastLocalSetup);
  }));
  $("#btn-local-model-setup").addEventListener("click", startLocalSetup);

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
  }
  async function loadDictSync() {
    try { renderDictSync(await api("/api/dict-sync")); } catch {}
  }
  $$('input[name="dict_share"]').forEach((r) => r.addEventListener("change", () => {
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
  let serverKeySet = {};             // 合言葉を保存してあるサーバーの URL → true（値はもらわない）
  let serverAuthFailed = new Set();  // 合言葉が違うと断られたサーバーの URL
  const needsKey = (u) => !!((foundServers.find((x) => x.url === u) || {}).auth || (findServerInfoByUrl(u) || {}).auth);
  function savedAsFound() {
    return serverLines().map((u) => ({
      url: u, name: serverNames[u] || (serverInfo[u] && serverInfo[u].name) || ipOf(u), via: "", ready: true, saved: true,
    }));
  }
  let searchedOnce = false;          // この画面で一度でもさがしたか
  let lastFoundUrls = new Set();     // 最後にさがしたとき見つかった URL
  function speedWord(ms) {
    const n = Number(ms) || 0;
    if (!n) return "";
    return n < 150 ? "速い" : n < 500 ? "ふつう" : "おそい";
  }
  // 使う / やめる / いつも使う の切り替え（保存は #set-servers と preferredServer のまま）
  function setServerUsed(s, use) {
    let lines = serverLines().filter((u) => u !== s.url);
    if (use) {
      lines = [...lines, s.url];
      if (!serverNames[s.url] && s.name) serverNames[s.url] = s.name;
      if (!preferredServer) preferredServer = s.url;
    } else if (preferredServer === s.url) {
      preferredServer = "";
    }
    $("#set-servers").value = lines.join("\n");
    refreshServerUi(foundServers);
    const nm = serverNames[s.url] || s.name;
    const msg = use ? `✓「${nm}」を使います。このまま話せば文字になります` : `「${nm}」を使うのをやめました`;
    $("#find-status").textContent = msg;
    autoSaveServers(use ? `✓「${nm}」を使います` : "✓ 使うパソコンを変えました");
  }
  // 見つかったパソコンの一覧と、それに合わせる AI・聞き取りの種類の表示をまとめて描き直す
  function refreshServerUi(list) {
    renderFound(list);
    syncLlmServerUi();
    renderServerModelBox();
  }
  function renderFound(list) {
    foundServers = list;
    const box = $("#found-servers");
    box.innerHTML = "";
    const lines = serverLines();
    const using = new Set(lines);
    const usingCount = list.filter((s) => using.has(s.url)).length;
    const prefUrl = preferredServer && using.has(preferredServer) ? preferredServer : lines[0];

    if (!list.length) {
      if (searchedOnce) {
        const empty = document.createElement("div");
        empty.className = "found-empty";
        empty.innerHTML = `<b>まだ見つかっていません</b>
          <ul>
            <li>使いたい別のパソコンで、OnseiMan は動いていますか</li>
            <li>このパソコンと同じ Wi-Fi（または Tailscale）につながっていますか</li>
          </ul>
          <button type="button" class="btn sm" data-act="guide">準備のしかたを見る</button>`;
        empty.querySelector('[data-act="guide"]').addEventListener("click", () => {
          const g = $("#server-guide");
          g.open = true;
          g.scrollIntoView({ block: "nearest", behavior: "smooth" });
        });
        box.appendChild(empty);
      }
      $("#btn-find-servers").textContent = searchedOnce ? "もう一度さがす" : "パソコンをさがす";
      return;
    }
    $("#btn-find-servers").textContent = "もう一度さがす";

    if (usingCount >= 2) {
      const note = document.createElement("p");
      note.className = "muted found-note";
      note.textContent = "2 台以上使うときは、ふだん「いつも使う」パソコンで文字にします。止まっているときだけ「予備」に切り替わります。";
      box.appendChild(note);
    }

    for (const s of list) {
      const row = document.createElement("div");
      const isUsing = using.has(s.url);
      row.className = "found-item" + (isUsing ? " is-using" : "");
      const sInfo = findServerInfoByUrl(s.url);
      const rawModel = s.model || (sInfo && sInfo.model) || "";

      // いまの状態（言葉で示す）
      let stateText = "";
      let stateCls = "";
      const keyNeeded = !!s.auth || needsKey(s.url);
      const keySaved = !!serverKeySet[normUrl(s.url)];
      const keyWrong = serverAuthFailed.has(normUrl(s.url));
      if (isUsing && keyWrong) {
        stateText = "合言葉が違います。入れ直してください";
        stateCls = "bad";
      } else if (isUsing && keyNeeded && !keySaved) {
        stateText = "合言葉が必要です。そのパソコンで決めた合言葉を入れてください";
        stateCls = "bad";
      } else if (s.saved) {
        if (searchedOnce && !lastFoundUrls.has(s.url)) {
          stateText = "見つかりません（電源が入っているか、そのパソコンで OnseiMan が動いているか確かめてください）";
          stateCls = "bad";
        }
      } else if (s.ready) {
        const sp = speedWord(s.ms);
        stateText = "使えます" + (sp ? ` ・ ${sp}` : "") + (keyNeeded ? " ・ 合言葉が必要です" : "");
        stateCls = "ok";
      } else {
        stateText = "準備中です（聞き取りのデータを読み込み中）。少し待ってから、もう一度さがしてください";
        stateCls = "wait";
      }

      // くわしく（専門的な情報はここへ）
      const ip = ipOf(s.url);
      const viaWord = s.via === "別経路" ? "別の道すじ（家の中と外など）" : s.via;
      const details = [
        `${/^100\./.test(ip) ? "Tailscale" : "家のネットワーク"} ${ip}`,
        viaWord,
        rawModel ? shortModelLabel(rawModel) : "",
        s.saved ? "" : (/(cuda|coreml|metal|gpu)/i.test(s.provider || "") ? "速い部品（GPU）で動作" : "ふつうの部品（CPU）で動作"),
        !s.saved && s.ai_available ? "AI 整形あり" : "",
        !s.saved && s.ms ? `返事 ${Number(s.ms) || 0}ms` : "",
      ].filter(Boolean).join(" ・ ");

      // 右側: 使う / 使っています / いつも使う / 予備
      let actions = "";
      if (!isUsing) {
        actions = `<button type="button" class="btn sm primary" data-act="use"${!s.saved && !s.ready ? " disabled" : ""}>使う</button>`;
      } else if (usingCount < 2) {
        actions = `<span class="srv-badge">✓ 使っています</span><button type="button" class="btn sm" data-act="stop">やめる</button>`;
      } else if (s.url === prefUrl) {
        actions = `<span class="srv-badge">✓ いつも使う</span><button type="button" class="btn sm" data-act="stop">やめる</button>`;
      } else {
        actions = `<span class="srv-badge sub">予備</span><button type="button" class="btn sm" data-act="pref">いつも使うにする</button><button type="button" class="btn sm" data-act="stop">やめる</button>`;
      }

      // 合言葉の入力欄: 要るのにまだ無い・違うときは行に、保存済みなら「くわしく」の中に出す
      const showKey = isUsing && (keyNeeded || keySaved);
      const keyInRow = showKey && (!keySaved || keyWrong);
      const keyForm = showKey ? `<div class="srv-key">
            <input type="password" class="inp srv-key-in" maxlength="128" autocomplete="off" spellcheck="false"
              aria-label="合言葉" placeholder="${keySaved ? "保存済み（変えるときだけ入れる）" : "合言葉"}">
            <button type="button" class="btn sm" data-act="key">保存</button>
            ${keySaved ? `<button type="button" class="btn sm" data-act="key-clear">消す</button>` : ""}
          </div>` : "";

      row.innerHTML = `<div class="srv-info">
          <div class="srv-name-row">
            <input class="srv-name" maxlength="40" aria-label="このパソコンの名前">
            <button type="button" class="srv-edit" data-act="rename">名前を変える</button>
          </div>
          ${stateText ? `<small class="srv-state ${stateCls}">${esc(stateText)}</small>` : ""}
          ${keyInRow ? keyForm : ""}
          <details class="srv-more"><summary>くわしく</summary><small>${esc(details)}</small>${showKey && !keyInRow ? keyForm : ""}</details>
        </div>
        <div class="srv-actions">${actions}</div>`;

      const nameIn = row.querySelector(".srv-name");
      const shown = serverNames[s.url] || s.name;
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
      nameIn.addEventListener("blur", commitName);
      nameIn.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); nameIn.blur(); }
        if (e.key === "Escape") { nameIn.value = shown; nameIn.blur(); }
      });
      row.querySelector('[data-act="rename"]').addEventListener("click", () => { nameIn.focus(); nameIn.select(); });
      const useBtn = row.querySelector('[data-act="use"]');
      if (useBtn) useBtn.addEventListener("click", () => setServerUsed(s, true));
      const stopBtn = row.querySelector('[data-act="stop"]');
      if (stopBtn) stopBtn.addEventListener("click", () => setServerUsed(s, false));
      const keyIn = row.querySelector(".srv-key-in");
      if (keyIn) {
        const saveKey = (value) => saveServerKey(s, value, keyIn);
        row.querySelector('[data-act="key"]').addEventListener("click", () => {
          if (!keyIn.value.trim()) { keyIn.focus(); return; }
          saveKey(keyIn.value);
        });
        keyIn.addEventListener("keydown", (e) => {
          if (e.key === "Enter" && !e.isComposing && keyIn.value.trim()) { e.preventDefault(); saveKey(keyIn.value); }
        });
        const clearBtn = row.querySelector('[data-act="key-clear"]');
        if (clearBtn) clearBtn.addEventListener("click", () => saveKey(""));
      }
      const prefBtn = row.querySelector('[data-act="pref"]');
      if (prefBtn) prefBtn.addEventListener("click", () => {
        preferredServer = s.url;
        refreshServerUi(foundServers);
        autoSaveServers(`✓ いつも「${serverNames[s.url] || s.name}」を使います`);
      });
      box.appendChild(row);
    }
  }
  // 合言葉を保存する（空なら消す）。値は画面にも本体の返事にも残さない
  async function saveServerKey(s, value, input) {
    const nm = serverNames[s.url] || s.name;
    const st = $("#find-status");
    try {
      const r = await api("/api/server/passphrase", { url: s.url, passphrase: value });
      serverKeySet = { ...(r.server_key_set || {}) };
      serverAuthFailed = new Set(r.server_auth_failed || []);
      st.textContent = !r.key_set
        ? `「${nm}」の合言葉を消しました`
        : r.checked
          ? `✓「${nm}」の合言葉を保存しました`
          : `✓「${nm}」の合言葉を保存しました（いまはつながらないため、合っているかはまだ確かめていません）`;
      noteSaved(r.key_set ? "✓ 合言葉を保存しました" : "合言葉を消しました");
      setTimeout(loadHeader, 600);
    } catch (e) {
      if (input) input.value = "";
      if (e.message === "合言葉が違います") serverAuthFailed.add(normUrl(s.url));
      st.textContent = `「${nm}」: ${e.message}`;
      toast(e.message, "err");
    }
    refreshServerUi(foundServers.length ? foundServers : savedAsFound());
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
          auth: !!s.auth,
        };
      }
      searchedOnce = true;
      lastFoundUrls = new Set(expanded.map((s) => s.url));
      refreshServerUi(displayList);
      const readyList = expanded.filter((s) => s.ready);
      const newReady = readyList.filter((s) => !using.has(s.url));
      if (!list.length) {
        st.textContent = existing.length ? "新しいパソコンは見つかりませんでした" : "見つかりませんでした";
      } else if (!readyList.length) {
        st.textContent = "見つかりましたが、まだ準備中です（聞き取りのデータを読み込み中）。少し待ってから、もう一度さがしてください";
      } else if (newReady.length) {
        st.textContent = `${readyList.length} 台見つかりました。使いたいパソコンの「使う」を押してください`;
      } else {
        st.textContent = "使っているパソコンが見つかりました";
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
      if (msg) noteSaved(msg);
      setTimeout(loadHeader, 600);
    } catch (e) {
      toast(e.message, "err");
    }
  }
  // 「アドレスを自分で書く」欄を直したら、上のチェックも合わせる
  $("#set-servers").addEventListener("input", () => {
    const searched = foundServers.filter((s) => !s.saved);
    refreshServerUi(searched.length ? searched : savedAsFound());
  });

  let serverModelSwitching = false;
  function serverModelDesc(id) {
    if (id === "cohere-transcribe-2.0") {
      return "高精度・14言語・フィラー除去内蔵（辞書は置き換えだけ）";
    }
    return "日本語特化・超高速・辞書の言葉を聞き取りやすくできる";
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
    labelEl.textContent = `${meta.name} で使う聞き取りの種類`;
    choices.innerHTML = "";
    const curId = meta.info.model_id || (meta.info.engine === "cohere" ? "cohere-transcribe-2.0" : "haas-ja-v1.0");
    for (const m of models) {
      const opt = document.createElement("label");
      opt.className = "place-opt" + (m.ready ? "" : " disabled");
      const active = curId === m.id;
      const stateText = !m.ready
        ? "まだ入っていません（そのパソコンで用意が必要です）"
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
          toast(`${meta.name} の聞き取りの種類を ${m.name} に切り替えました`);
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
      statusEl.textContent = "そのパソコンに入っている聞き取りの種類を、ここで切り替えられます";
    }
  }

  // 設定: 左の項目を押すと、その項目だけを出す（最後に見た項目を覚えておく）
  function showSettingsSection(sec) {
    if (sec === "view") sec = "display";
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

  let focusBeforeUpdateOverlay = null;
  function setUpdateOverlayOpen(open) {
    const ov = $("#update-overlay");
    if (open && ov && ov.hidden) focusBeforeUpdateOverlay = document.activeElement;
    if (ov) ov.hidden = !open;
    const tb = $(".topbar");
    const mn = $(".main");
    if (tb) tb.inert = open;
    if (mn) mn.inert = open;
    // 出したら中へフォーカスを移す（後ろは操作できないので、読み上げとキー操作が迷わないように）
    if (open && ov) ov.focus();
    else if (!open && focusBeforeUpdateOverlay && document.contains(focusBeforeUpdateOverlay)) {
      focusBeforeUpdateOverlay.focus();
      focusBeforeUpdateOverlay = null;
    }
  }
  // 更新の画面のボタンを出し、そこへフォーカスを移す
  function showUpdateOverlayActions() {
    $("#upd-ov-actions").hidden = false;
    $("#btn-upd-ov-close").focus();
  }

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

  // 「今すぐ更新」（お知らせの帯と、設定の「新しい版」の両方から）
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

    setUpdateOverlayOpen(true);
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

      // 本体の状態を 1 回取りに行く。{ ok, st }（つながらなければ ok=false）
      async function probeState() {
        const ctrl = new AbortController();
        const tid = setTimeout(() => ctrl.abort(), 1200);
        try {
          const r = await fetch("/api/state?header_only=1", { credentials: "same-origin", signal: ctrl.signal });
          const st = r.ok ? await r.json().catch(() => null) : null;
          return { ok: r.ok, st };
        } catch {
          return { ok: false, st: null };
        } finally {
          clearTimeout(tid);
        }
      }

      const beforeVersion = pageVersion;
      let restarted = false;
      let afterState = null;   // 起動し直した本体の状態（つながったときだけ）
      for (let i = 0; i < 25; i++) {
        await sleep(600);
        const p = await probeState();
        if (!p.ok) { restarted = true; break; }
        if (p.st && p.st.version && beforeVersion && p.st.version !== beforeVersion) {
          restarted = true;
          afterState = p.st;
          break;
        }
      }

      if (!restarted) {
        $("#upd-ov-title").textContent = "再起動の確認がタイムアウトしました";
        $("#upd-ov-err").textContent = "自動で開き直らない場合は、OnseiMan を起動し直してください。";
        $("#upd-ov-err").hidden = false;
        $("#btn-upd-ov-close").textContent = "閉じる";
        showUpdateOverlayActions();
        $("#btn-upd-ov-close").onclick = () => {
          setUpdateOverlayOpen(false);
          updateInProgress = false;
          resetUpdateButtons();
        };
        return;
      }

      setUpdateStep(2, "done");
      setUpdateStep(3, "active");
      $("#upd-ov-sub").textContent = "新しい OnseiMan を起動しています。まもなく新しい画面が自動で開きます…";
      // 止まっただけでは成否が分からないので、またつながったら版を見て確かめる
      // （更新できなかったときは前の版が起動し直し、お知らせに理由が入る）
      for (let i = 0; i < 12 && !afterState; i++) {
        await sleep(1000);
        const p = await probeState();
        if (p.ok && p.st) afterState = p.st;
      }
      const judged = Logic.judgeUpdateResult(beforeVersion, afterState);

      if (judged.kind === "failed") {
        setUpdateStep(3, "pending");
        $("#upd-ov-title").textContent = "更新できませんでした";
        $("#upd-ov-sub").textContent = "前の版のまま動いています。";
        $("#upd-ov-err").textContent = judged.message;
        $("#upd-ov-err").hidden = false;
        $("#ver-status").textContent = judged.message;
        $("#btn-upd-ov-close").textContent = "閉じる";
        showUpdateOverlayActions();
        $("#btn-upd-ov-close").onclick = () => {
          setUpdateOverlayOpen(false);
          updateInProgress = false;
          resetUpdateButtons();
          loadHeader();
        };
        return;
      }
      if (judged.kind === "unknown") {
        // この画面からは新しい本体に届かない（起動し直すとつなぎ先が変わる）。完了とは言い切らない
        setUpdateStep(3, "done");
        $("#upd-ov-title").textContent = "OnseiMan を起動し直しました";
        $("#upd-ov-sub").textContent = "新しく開いた OnseiMan の画面で、更新できたかを確かめてください。更新できなかったときは、その画面にお知らせが出ます。この古い画面は閉じて大丈夫です。";
        $("#btn-upd-ov-close").textContent = "この画面を閉じる";
        showUpdateOverlayActions();
        $("#btn-upd-ov-close").onclick = () => {
          try { window.close(); } catch {}
          setUpdateOverlayOpen(false);
          $("#disconnected-banner").hidden = false;
          toast("ブラウザの制限で閉じない場合は、右上の × でこの画面を閉じてください");
        };
        return;
      }

      setUpdateStep(3, "done");
      $("#upd-ov-title").textContent = `${verTag(doneVer)} への更新が完了しました`;
      $("#upd-ov-sub").textContent = "新しく開いた OnseiMan の画面をお使いください。この古い画面は閉じて大丈夫です。";
      $("#btn-upd-ov-close").textContent = "この画面を閉じる";
      showUpdateOverlayActions();
      $("#btn-upd-ov-close").onclick = () => {
        try { window.close(); } catch {}
        setUpdateOverlayOpen(false);
        $("#disconnected-banner").hidden = false;
        toast("ブラウザの制限で閉じない場合は、右上の × でこの画面を閉じてください");
      };
      try { window.close(); } catch {}
    }

    try {
      const res = await api("/api/update/run", {});
      await waitForRestartAndFinish(res.version || targetVer);
    } catch (e) {
      if ((e && e.offline) || e instanceof TypeError) {
        await waitForRestartAndFinish(targetVer);
        return;
      }
      const msg = (e && e.message) ? e.message : "更新に失敗しました";
      $("#upd-ov-title").textContent = "更新できませんでした";
      $("#upd-ov-sub").textContent = "前の版のまま動き続けています。下の理由を確かめて、もう一度お試しください。";
      $("#upd-ov-err").textContent = msg;
      $("#upd-ov-err").hidden = false;
      $("#ver-status").textContent = `更新できませんでした: ${msg}`;
      $("#btn-upd-ov-close").textContent = "閉じる";
      showUpdateOverlayActions();
      $("#btn-upd-ov-close").onclick = () => {
        setUpdateOverlayOpen(false);
        updateInProgress = false;
        resetUpdateButtons();
      };
    }
  }
  $("#btn-update-run").addEventListener("click", () => runUpdate($("#update-banner").dataset.version || ""));

  // 設定の「新しい版」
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
    } catch {
      $("#ver-status").textContent = "確かめられませんでした（インターネットにつながっているか確かめてください）";
    } finally {
      btn.disabled = false;
    }
  });
  $("#btn-ver-run").addEventListener("click", () => runUpdate($("#btn-ver-run").dataset.version || ""));
  // 右上の版・キー・接続ピル → 対応する設定項目へ
  $("#ver-btn").addEventListener("click", openUpdateSection);
  $("#hotkey-btn").addEventListener("click", () => {
    switchTab("settings");
    showSettingsSection("basic");
  });
  $("#conn").addEventListener("click", () => {
    switchTab("settings");
    showSettingsSection("place");
  });

  // ---- 認識役のサーバーが古い版のとき ----
  function renderServerOutdated(list) {
    const box = $("#server-old-banner");
    const key = (list || []).map((s) => `${s.url}@${s.version}`).join(",");
    let later = "";
    try { later = sessionStorage.getItem("onseiman.serverOldLater") || ""; } catch {}
    if (!list || !list.length || later === key) { box.hidden = true; return; }
    box.hidden = false;
    box.dataset.key = key;
    const names = list.map((s) => `${s.name}（${s.version}）`).join("、");
    $("#sob-title").textContent = `別のパソコン（サーバー）の OnseiMan が古い版です: ${names}`;
  }
  // 録音キーが読めない・見張りを始められなかったときの知らせ（直るまで出し続ける）
  function renderHotkeyWarning(text) {
    const box = $("#hotkey-warn-banner");
    if (!box) return;
    const msg = String(text || "");
    box.hidden = !msg;
    if (!msg) return;
    $("#hkw-text").textContent = msg;
    // キー名の問題なら設定で選び直せる。見張りを始められないときは起動し直すしかないので、ボタンは出さない
    $("#btn-hotkey-warn-open").hidden = !msg.includes("選び直して");
  }
  // 設定ファイルが壊れていた・更新できなかったなどのお知らせ（「閉じる」まで出し続ける）
  function renderNotices(list) {
    const box = $("#notice-banner");
    if (!box) return;
    const items = Array.isArray(list) ? list.map((s) => String(s || "")).filter(Boolean) : [];
    box.hidden = !items.length;
    const key = items.join("\n");
    if (box.dataset.key === key) return;
    box.dataset.key = key;
    $("#notice-list").replaceChildren(...items.map((t) => {
      const p = document.createElement("span");
      p.className = "muted notice-item";
      p.textContent = t;
      return p;
    }));
  }
  $("#btn-notice-close").addEventListener("click", async () => {
    $("#notice-banner").hidden = true;
    try { await api("/api/notices/ack", {}); } catch {}
  });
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
  let micTestFails = 0;
  async function pollMicTest() {
    clearTimeout(micTimer);
    try {
      const t = await api("/api/mic_test");
      micTestFails = 0;
      renderMicTest(t);
      if (t.state === "recording" || t.state === "recognizing") micTimer = setTimeout(pollMicTest, 150);
    } catch (e) {
      // 1 回の失敗で止めず、少し間をあけて確かめ直す
      micTestFails += 1;
      if (Logic.shouldRetryPoll(micTestFails)) {
        micTimer = setTimeout(pollMicTest, 400 * micTestFails);
        return;
      }
      micTestFails = 0;
      // あきらめるときは「試す」を押せるように戻し、理由を出す
      renderMicTest({ state: "error", verdict: `確かめられませんでした: ${e.message}`, verdict_kind: "ng" });
      $("#btn-mic-test").disabled = false;
    }
  }
  $("#btn-mic-test").addEventListener("click", async () => {
    try {
      await api("/api/mic_test/start", {});
      pollMicTest();
    } catch (e) { toast(e.message, "err"); }
  });

  // ---- Navigation & Accessibility ----
  let saveTimer = null;
  function switchTab(tab) {
    if (saveTimer) {
      clearTimeout(saveTimer);
      saveTimer = null;
      saveDict();
    }
    $$("nav .seg-btn").forEach((b) => b.setAttribute("aria-selected", String(b.dataset.tab === tab)));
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

  function switchDictTab(k) {
    $$("[data-dtab]").forEach((x) => x.setAttribute("aria-selected", String(x.dataset.dtab === k)));
    for (const key of ["rep", "snip", "fil"]) {
      const el = $(`#dtab-${key}`);
      if (el) el.hidden = key !== k;
    }
  }
  $$("[data-dtab]").forEach((b) => b.addEventListener("click", () => switchDictTab(b.dataset.dtab)));

  function bindTablistKeys(containerSel, onActivate) {
    const bar = $(containerSel);
    if (!bar) return;
    bar.addEventListener("keydown", (ev) => {
      const tabs = Array.from(bar.querySelectorAll('[role="tab"]'));
      if (!tabs.length) return;
      const cur = tabs.indexOf(document.activeElement);
      if (cur < 0) return;
      let next = null;
      if (ev.key === "ArrowRight") next = (cur + 1) % tabs.length;
      else if (ev.key === "ArrowLeft") next = (cur - 1 + tabs.length) % tabs.length;
      else if (ev.key === "Home") next = 0;
      else if (ev.key === "End") next = tabs.length - 1;
      if (next !== null) {
        ev.preventDefault();
        tabs[next].focus();
        onActivate(tabs[next]);
      }
    });
  }
  bindTablistKeys("nav.seg", (b) => switchTab(b.dataset.tab));
  bindTablistKeys(".subtabs", (b) => switchDictTab(b.dataset.dtab));

  document.addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-goto]");
    if (!btn) return;
    const [tab, sub] = String(btn.dataset.goto || "").split(":");
    if (!tab) return;
    switchTab(tab);
    if (tab === "settings" && sub) showSettingsSection(sub);
    if (tab === "dict" && sub) switchDictTab(sub);
  });

  // ---- State / History / Candidates ----
  // 上の表示（接続・録音キー・候補の数・お知らせ）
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
    const b = String(st.backend || "");
    const isLan = b.startsWith("LAN");
    const isLoc = b.startsWith("Local");
    const isDown = b === "未接続" || b.includes("失敗") || b.includes("エラー");
    const mTag = st.active_model && (isLan || isLoc) ? `（${shortModelLabel(st.active_model)}）` : "";
    $("#hdr-backend").textContent = st.server_name && isLan
      ? `${st.server_name} で認識${mTag}` : `${friendlyStatus(st.backend)}${mTag}`;
    $("#conn").title = st.backend ? `声を文字にする場所の設定を開く（いま: ${st.backend}）` : "声を文字にする場所の設定を開く";
    $("#conn").dataset.state = (isLan || isLoc) ? "ok" : isDown ? "down" : "idle";
    $("#hdr-hotkey").textContent = friendlyKey(st.hotkey || "ralt") + (st.hotkey_extra ? ` / ${friendlyKey(st.hotkey_extra)}` : "");
    $$(".help-hk").forEach((k) => { k.textContent = friendlyKey(st.hotkey || "ralt"); });
    const isHold = String(st.hotkey_mode || "").toLowerCase() === "hold"
      || String(st.hotkey_info || "").includes("長押し");
    const s2 = $("#hp-step2-text");
    const s3 = $("#hp-step3-text");
    if (s2) s2.innerHTML = isHold ? "押している間<br>話す" : "押して離して<br>話す";
    if (s3) s3.innerHTML = isHold ? "離すと<br>入力" : "もう一度押すと<br>入力";
    $$(".help-cancel-hk").forEach((k) => { k.textContent = friendlyKey(st.cancel_key || "esc"); });

    const cc = $("#cand-count");
    const candCount = typeof st.candidates_count === "number" ? st.candidates_count : (st.candidates || []).length;
    cc.textContent = String(candCount);
    cc.classList.toggle("has-items", candCount > 0);
    renderJustUpdated(st.just_updated_from, st.version);
    renderUpdate(st.update);
    renderServerOutdated(st.server_outdated);
    renderHotkeyWarning(st.hotkey_warning);
    renderNotices(st.notices);
    renderVersionCard(st);
    // 右上の版のボタン: 新しい版があれば色を変えて知らせる
    const pill = $("#ver-btn");
    pill.classList.toggle("has-update", !!st.update);
    $("#ver-pill-text").textContent = st.update ? `${st.version} → ${st.update.version}` : (st.version || "-");
    pill.title = st.update ? "新しい版があります。押すと「新しい版」を開きます" : "押すと「新しい版」を開きます（更新を確認できます）";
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
      return null;
    } catch (e) {
      markPollFail();
      console.error(e);
      return e;   // 読めなかった理由（「読み直す」で知らせる）
    } finally {
      pollInFlightCount = Math.max(0, pollInFlightCount - 1);
    }
  }
  // 「読み直す」: 読めたかどうかで知らせを出し分ける
  async function reloadWithToast() {
    const err = await loadState(true);
    if (err) toast(`読み直せませんでした。${err.message || ""}`, "err");
    else toast("読み直しました");
  }

  // 「LAN (cpu)」「LAN-cpu+AI」などを、使う人に分かる言葉に
  function friendlyStatus(s) {
    s = s || "";
    if (s.startsWith("LAN")) return "別のパソコンで認識";
    if (s.startsWith("Local")) return "このパソコンで認識";
    if (s === "未接続") return "つながっていません";
    return s || "準備中";
  }
  function friendlyBackend(b, stripAi = false) {
    b = b || "";
    let label = b.startsWith("LAN") ? "別のパソコン" : b.startsWith("Local") ? "このパソコン" : b.split(/[+×]/)[0];
    if (b.includes("整えずに")) label += "（AI を待たずに入力）";
    else if (!stripAi && b.includes("+AI")) label += "＋AI整形";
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
      [`${n(s.chars)}<small>文字</small>`, "声で入力した文字"],
      [saved, "キーボード入力比の節約"],
      [`${n(s.chars_per_min)}<small>文字/分</small>`, "話す速さ"],
      [`${n(s.active_days)}<small>日</small>`, `使った日数（連続 ${n(s.streak)} 日）`],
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

  function historyKey(h) {
    if (!h) return "";
    return `${h.timestamp || ""}|${h.audio || ""}|${h.raw_text || h.text || ""}`;
  }

  function clearDetailSelection() {
    lastDetailSel = "";
    const btn = $("#btn-quick-dict");
    if (btn) btn.textContent = "辞書に登録";
  }

  function setDetailEmpty(empty) {
    $("#detail-raw").disabled = empty;
    $("#detail-final").disabled = empty;
    $("#btn-copy").disabled = empty;
    $("#btn-quick-dict").disabled = empty;
    $("#btn-learn-manual").disabled = empty;
    if (empty) {
      $("#detail-meta").textContent = "履歴を選んでください";
      $("#detail-raw").value = "";
      $("#detail-final").value = "";
      $("#btn-play-sel").disabled = true;
      $("#btn-retry-sel").disabled = true;
      clearDetailSelection();
    }
  }

  function renderHistory() {
    const q = ($("#hist-search").value || "").trim().toLowerCase();
    const list = $("#hist-list");
    const hadFocus = list.contains(document.activeElement);
    const entries = state.history || [];
    if (selectedKey) {
      selectedIdx = entries.findIndex((h) => historyKey(h) === selectedKey);
    } else if (selectedIdx >= entries.length) {
      selectedIdx = -1;
    }

    const filtered = entries.map((h, i) => ({ ...h, _idx: i }))
      .filter((h) => !q || h.text.toLowerCase().includes(q) || h.raw_text.toLowerCase().includes(q));
    if (!filtered.length) {
      list.innerHTML = `<div class="empty">${q ? `「${esc(q)}」は見つかりません` : "認識履歴はまだありません"}</div>`;
      selectedIdx = -1;
      selectedKey = "";
      detailDirty = false;
      setDetailEmpty(true);
      syncPlayButtons();
      return;
    }

    const visibleMatch = filtered.some((h) => h._idx === selectedIdx);
    if (!visibleMatch && !(detailDirty && selectedIdx >= 0)) {
      selectedIdx = filtered[0]._idx;
      selectedKey = historyKey(entries[selectedIdx]);
      detailDirty = false;
    }

    const frag = document.createDocumentFragment();
    for (const h of filtered) {
      const isSel = h._idx === selectedIdx;
      const isAi = !h.failed && String(h.backend || "").includes("+AI");
      const div = document.createElement("div");
      div.className = "hist-item" + (isSel ? " selected" : "") + (h.failed ? " is-failed" : "");
      div.dataset.idx = String(h._idx);
      // 中にボタンがあるので listbox/option ではなく list/listitem にし、選んでいる行は aria-current で示す
      div.setAttribute("role", "listitem");
      if (isSel) div.setAttribute("aria-current", "true");
      div.tabIndex = isSel ? 0 : -1;
      div.innerHTML = `
        <div class="hist-meta">
          ${h.has_audio ? `<button type="button" class="play-btn" data-audio="${esc(h.audio)}" title="録音を聞く" aria-label="録音を聞く">▶</button>` : ""}
          <span>${esc(h.timestamp)}</span>
          ${isAi ? '<span class="tag ai" title="AI で整えました">AI</span>' : ""}
          ${h.failed ? "" : `<span class="tag" title="${esc(h.backend)}">${esc(friendlyBackend(h.backend, true))} · ${secs(h.elapsed_ms)}</span>`}
        </div>
        ${h.failed
          ? `<div class="hist-failed"><span>${esc(h.failed)}</span>${h.has_audio ? `<button type="button" class="btn sm retry-btn"${retryBusy ? " disabled" : ""}>もう一度文字にする</button>` : ""}</div>`
          : `<div class="hist-text">${esc(h.text)}</div>`}
        ${!h.failed && h.ai_error ? `<div class="hist-ai-error">AI で整えられませんでした（${esc(h.ai_error)}）。整える前の文を入力しました</div>` : ""}`;
      frag.appendChild(div);
    }
    list.replaceChildren(frag);
    if (selectedIdx >= 0) {
      syncDetailPanel(entries[selectedIdx]);
    }
    syncPlayButtons();
    if (hadFocus) {
      list.querySelector(".hist-item.selected")?.focus({ preventScroll: true });
    }
  }

  function syncDetailPanel(h) {
    if (!h) {
      setDetailEmpty(true);
      return;
    }
    setDetailEmpty(false);
    $("#detail-meta").textContent = h.failed ? h.timestamp : `${h.timestamp} · ${friendlyBackend(h.backend)}（${secs(h.elapsed_ms)}）`;
    $("#btn-retry-sel").disabled = retryBusy || !h.has_audio;
    if (!detailDirty) {
      $("#detail-raw").value = h.raw_text || h.text;
      if (document.activeElement !== $("#detail-final")) {
        $("#detail-final").value = h.text;
      }
    }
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
  $("#hist-list").addEventListener("keydown", (ev) => {
    if (ev.target.closest("button")) return;
    const items = $$("#hist-list .hist-item");
    if (!items.length) return;
    const cur = ev.target.closest(".hist-item") || $("#hist-list .hist-item.selected");
    const pos = Math.max(0, items.indexOf(cur));
    let nextPos = null;
    if (ev.key === "ArrowDown") nextPos = Math.min(items.length - 1, pos + 1);
    else if (ev.key === "ArrowUp") nextPos = Math.max(0, pos - 1);
    else if (ev.key === "Home") nextPos = 0;
    else if (ev.key === "End") nextPos = items.length - 1;
    else if (ev.key === "Enter" && !ev.isComposing) {
      ev.preventDefault();
      copyCurrent();
      return;
    }
    if (nextPos !== null) {
      ev.preventDefault();
      const nextEl = items[nextPos];
      if (nextEl && nextEl.dataset.idx != null) {
        selectHistory(Number(nextEl.dataset.idx));
        nextEl.focus({ preventScroll: false });
      }
    }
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
      b.setAttribute("aria-label", on ? "再生を止める" : "録音を聞く");
    });
    const sel = state.history[selectedIdx];
    const btn = $("#btn-play-sel");
    if (btn) {
      btn.disabled = !(sel && sel.has_audio);
      btn.textContent = sel && sel.audio === now && now ? "■ 止める" : "▶ 録音を聞く";
    }
  }

  function selectHistory(idx) {
    const h = state.history[idx];
    if (!h) return;
    selectedIdx = idx;
    selectedKey = historyKey(h);
    detailDirty = false;
    clearDetailSelection();
    setDetailEmpty(false);
    $("#detail-meta").textContent = h.failed ? h.timestamp : `${h.timestamp} · ${friendlyBackend(h.backend)}（${secs(h.elapsed_ms)}）`;
    $("#detail-raw").value = h.raw_text || h.text;
    $("#detail-final").value = h.text;
    $("#btn-retry-sel").disabled = retryBusy || !h.has_audio;
    syncPlayButtons();
    const list = $("#hist-list");
    const prev = list.querySelector(".hist-item.selected");
    if (prev) {
      prev.classList.remove("selected");
      prev.removeAttribute("aria-current");
      prev.tabIndex = -1;
    }
    const next = list.querySelector(`.hist-item[data-idx="${idx}"]`);
    if (next) {
      next.classList.add("selected");
      next.setAttribute("aria-current", "true");
      next.tabIndex = 0;
    }
  }

  function captureDetailSelection(el) {
    const raw = el.value.substring(el.selectionStart || 0, el.selectionEnd || 0).replace(/\s+/g, " ").trim();
    if (raw && raw.length <= 30) {
      lastDetailSel = raw;
      const short = raw.length > 10 ? raw.slice(0, 10) + "…" : raw;
      $("#btn-quick-dict").textContent = `「${short}」を辞書に登録`;
    } else if (!raw) {
      clearDetailSelection();
    }
  }
  for (const id of ["#detail-raw", "#detail-final"]) {
    const el = $(id);
    el.addEventListener("select", () => captureDetailSelection(el));
    el.addEventListener("mouseup", () => captureDetailSelection(el));
    el.addEventListener("keyup", () => captureDetailSelection(el));
  }
  $("#detail-final").addEventListener("input", () => {
    if (selectedIdx >= 0) detailDirty = true;
  });

  // 「もう一度文字にする」: 本体は文字にし終えてから返事をするので、その返事を待って結果を知らせる
  let retryBusy = false;
  const RETRY_LABEL = "もう一度文字にする";
  function syncRetryButtons() {
    const sel = state.history[selectedIdx];
    const main = $("#btn-retry-sel");
    main.disabled = retryBusy || !(sel && sel.has_audio);
    main.textContent = retryBusy ? "文字にしています…" : RETRY_LABEL;
    $$("#hist-list .retry-btn").forEach((b) => { b.disabled = retryBusy; });
  }
  async function retryEntry(h) {
    if (retryBusy) return;
    if (!h || !h.has_audio) return toast("この履歴の音声は残っていません", "err");
    retryBusy = true;
    syncRetryButtons();
    toast("もう一度文字にしています…（長い録音は時間がかかります）");
    try {
      const r = await api("/api/retry", { timestamp: h.timestamp, audio: h.audio });
      if (r.text) toast("文字にし直しました（結果をコピーしました）");
      else toast("文字にし直しましたが、聞き取れる言葉がありませんでした", "err");
    } catch (e) {
      toast(`文字にし直せませんでした: ${e.message}`, "err");
    } finally {
      retryBusy = false;
      syncRetryButtons();
      loadState();
    }
  }

  async function copyCurrent() {
    const txt = $("#detail-final").value;
    if (!txt) return;
    try {
      await api("/api/copy", { text: txt });
      toast("コピーしました");
    } catch (e) { toast(e.message, "err"); }
  }

  bindDebouncedSearch($("#hist-search"), renderHistory, 120);
  $("#btn-refresh").addEventListener("click", reloadWithToast);
  $("#btn-revert-ai").addEventListener("click", async () => {
    try {
      await api("/api/revert_last_ai", {});
      toast("元の文に戻しました");
      loadState();
    } catch (e) { toast(e.message, "err"); }
  });
  $("#btn-cand-refresh").addEventListener("click", reloadWithToast);
  $("#btn-copy").addEventListener("click", copyCurrent);
  $("#btn-play-sel").addEventListener("click", () => { const h = state.history[selectedIdx]; if (h) togglePlay(h.audio); });
  $("#btn-retry-sel").addEventListener("click", () => retryEntry(state.history[selectedIdx]));

  // Quick dictionary modal
  const qm = $("#quick-modal");
  $("#btn-quick-dict").addEventListener("click", () => {
    if (selectedIdx < 0) return;
    $("#qm-src").value = lastDetailSel;
    $("#qm-dst").value = "";
    qm.showModal();
    setTimeout(() => ($("#qm-src").value ? $("#qm-dst") : $("#qm-src")).focus(), 40);
  });
  $("#qm-src").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); $("#qm-dst").focus(); }
  });
  $("#qm-dst").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); $("#qm-ok").click(); }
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
        detailDirty = false;
        toast(`学習候補に追加しました (${r.added}件)`);
        loadState();
      } else {
        toast("直した所が見つかりません。「入力した文」を直してから押してください", "err");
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

  function highlightDiff(text, needle, cls) {
    const src = String(text || "");
    const ndl = String(needle || "");
    if (!ndl) return esc(src);
    const idx = src.indexOf(ndl);
    if (idx < 0) return esc(src);
    return `${esc(src.slice(0, idx))}<mark class="${cls}">${esc(ndl)}</mark>${esc(src.slice(idx + ndl.length))}`;
  }

  function renderCandidates() {
    renderDismissed();
    const box = $("#cand-list");
    box.innerHTML = "";
    if (!state.candidates.length) {
      box.innerHTML = '<div class="empty">学習候補はありません<br><span class="muted meta-sm">貼り付け後に直した語句が自動で出ます。認識履歴で「直した所を学習」からも追加できます。</span></div>';
      return;
    }
    for (const c of state.candidates) {
      const card = document.createElement("div");
      card.className = "cand-card";
      card.innerHTML = `
        <div class="cand-main">
          <div class="cand-pair">
            <span class="src">${esc(c.src)}</span>
            <span class="muted">→</span>
            <span class="dst">${esc(c.dst)}</span>
            <span class="tag">${Number(c.count) || 0}回</span>
          </div>
          ${c.example_before ? `<div class="cand-ex">${highlightDiff(c.example_before, c.src, "hl-src")} → ${highlightDiff(c.example_after, c.dst, "hl-dst")}</div>` : ""}
        </div>
        <div class="btn-row">
          <button type="button" class="btn primary sm" data-act="ok">辞書に登録</button>
          <button type="button" class="btn sm" data-act="later">あとで</button>
          <button type="button" class="icon-x" data-act="no" title="この候補を消します（同じ直しをまたしたら、もう一度出します）" aria-label="この候補を消す">×</button>
        </div>`;
      card.querySelector('[data-act="ok"]').addEventListener("click", async () => {
        // 辞書の画面と同じく、短い言葉は登録の前に確かめる
        if (!(await okToReplace(c.src, c.dst))) return;
        try {
          await api("/api/candidates/approve", { src: c.src, dst: c.dst });
          toast(`辞書に登録しました: ${c.src} → ${c.dst}`);
          loadState();
        } catch (e) { toast(e.message, "err"); }
      });
      card.querySelector('[data-act="later"]').addEventListener("click", () => {
        card.remove();
        if (!box.querySelector(".cand-card")) {
          box.innerHTML = '<div class="empty">いま表示中の候補はありません（再読み込みでまた確認できます）</div>';
        }
        toast("あとで、もう一度出します");
      });
      card.querySelector('[data-act="no"]').addEventListener("click", async () => {
        try {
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
        } catch (e) { toast(e.message, "err"); }
      });
      box.appendChild(card);
    }
  }

  // ---- Dictionary ----
  function updateDictCounts() {
    const groups = new Set([...Object.values(dictData.replacements || {}), ...(dictData.hotwords || [])]);
    const rc = $("#dict-count-rep");
    const sc = $("#dict-count-snip");
    const fc = $("#dict-count-fil");
    if (rc) rc.textContent = String(groups.size);
    if (sc) sc.textContent = String(Object.keys(dictData.snippets || {}).length);
    if (fc) fc.textContent = String((dictData.fillers || []).length);
  }

  function initDictGuideState() {
    const box = $("#dict-guide-box");
    if (!box || box.dataset.inited) return;
    box.dataset.inited = "1";
    let saved = null;
    try { saved = localStorage.getItem("onseiman.dictGuideOpen"); } catch {}
    if (saved === "1" || saved === "0") {
      box.open = saved === "1";
    } else {
      const count = Object.keys(dictData.replacements || {}).length + (dictData.hotwords || []).length;
      box.open = count === 0;
    }
    box.addEventListener("toggle", () => {
      try { localStorage.setItem("onseiman.dictGuideOpen", box.open ? "1" : "0"); } catch {}
    });
  }

  async function loadDict() {
    try {
      // 保存の途中なら、終わってから読み直す（古い内容をくらべる元にしないため）
      await dictSaveChain.catch(() => {});
      dictData = await api("/api/dict");
      dictBase = structuredClone(dictData);
      renderDict();
      initDictGuideState();
    } catch (e) {
      toast(e.message, "err");
    }
  }

  function sizeSrcInput(inp, text) {
    let ch = 0;
    for (const c of String(text || "")) {
      ch += /[\u0020-\u007e]/.test(c) ? 1.05 : 1.95;
    }
    inp.style.width = `${Math.max(3.2, Math.ceil(ch * 10) / 10 + 0.8)}ch`;
  }

  // 置き換えは「正しい言葉」ごとにまとめて表示する。どこを直しても、少し待つと自動で保存する
  function renderReplacements() {
    updateDictCounts();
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
      const wlist = srcs.get(w) || [];
      groups.delete(w);
      groups.set(w, wlist);
    }
    list.innerHTML = "";
    const keys = [...groups.keys()].reverse().filter((dst) => !q || dst.toLowerCase().includes(q)
      || groups.get(dst).some((s) => s.toLowerCase().includes(q)));
    if (!keys.length) {
      list.innerHTML = `<div class="empty">${q ? `「${esc(q)}」は見つかりません` : "まだ登録がありません"}</div>`;
      return;
    }
    const frag = document.createDocumentFragment();
    for (const dst of keys) {
      const row = document.createElement("div");
      row.className = "rep-row";
      row.innerHTML = `
        <input class="rep-dst" value="${esc(dst)}" title="ここを書き換えると、まとめて直ります" aria-label="正しい言葉">
        <div class="rep-srcs"></div>
        <button type="button" class="icon-x" title="この行を全部消す" aria-label="この行を削除">×</button>`;
      const srcBox = row.querySelector(".rep-srcs");
      for (const src of groups.get(dst)) {
        const chip = document.createElement("span");
        chip.className = "src-chip";
        chip.innerHTML = `<input type="text" class="src-text" spellcheck="false" title="クリックで直せます" aria-label="聞き間違えた言い方を編集"><button type="button" title="消す" aria-label="${esc(src)} を消す">×</button>`;
        const txt = chip.querySelector(".src-text");
        txt.value = src;
        sizeSrcInput(txt, src);
        txt.addEventListener("input", () => sizeSrcInput(txt, txt.value));
        const commitSrc = () => {
          const v = txt.value.trim();
          if (v === src) return;
          delete dictData.replacements[src];
          if (v) dictData.replacements[v] = dst;
          changed(false, "rep");
        };
        txt.addEventListener("blur", commitSrc);
        txt.addEventListener("keydown", (e) => {
          if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); txt.blur(); }
          if (e.key === "Escape") { txt.value = src; sizeSrcInput(txt, src); txt.blur(); }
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
      add.setAttribute("aria-label", `「${dst}」の聞き間違えた言い方を追加`);
      add.addEventListener("keydown", async (e) => {
        if (e.key !== "Enter" || e.isComposing) return;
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
        changed(false, "rep");
      };
      dstIn.addEventListener("blur", commitDst);
      dstIn.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.isComposing) dstIn.blur();
        if (e.key === "Escape") { dstIn.value = dst; dstIn.blur(); }
      });
      row.querySelector(".icon-x").addEventListener("click", () => {
        const prev = structuredClone(dictData);
        for (const s of groups.get(dst)) delete dictData.replacements[s];
        dictData.hotwords = (dictData.hotwords || []).filter((w) => w !== dst);
        changed(false, "rep");
        toastAction(`「${dst}」を消しました`, "元に戻す", () => {
          dictData = prev;
          changed(false, "rep");
        });
      });
      frag.appendChild(row);
    }
    list.replaceChildren(frag);
  }

  // 短い言葉を置き換えると、ふだんの言葉まで変わってしまう。そのときだけ確かめる
  async function okToReplace(src, dst) {
    if (!Logic.isShortWord(src)) return true;
    return askConfirm(
      "短い言葉です",
      `「${src}」は短い言葉なので、ふだん「${src}」と話したときも、全部「${dst}」になります。\n登録しますか？`,
      "登録する", "やめる");
  }

  let dictSaveStateTimer = null;
  function renderFillerChips() {
    updateDictCounts();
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
    } else if (scope === "fil") {
      renderFillerChips();
    } else {
      renderDict();
    }
    if (focusDst) {
      const row = [...$$(".rep-row")].find((r) => r.querySelector(".rep-dst").value === focusDst);
      row?.querySelector(".src-add")?.focus();
    }
    clearTimeout(dictSaveStateTimer);
    const st = $("#dict-save-state");
    st.classList.remove("err-text");
    st.textContent = "保存しています…";
    clearTimeout(saveTimer);
    saveTimer = setTimeout(saveDict, 600);
  }

  // 辞書の保存は 1 つずつ順に行う（前の保存の結果を、次の保存の「読み込んだ時点の内容」に使うため）
  function saveDict() {
    dictSaveChain = dictSaveChain.then(saveDictNow, saveDictNow);
    return dictSaveChain;
  }
  async function saveDictNow() {
    const st = $("#dict-save-state");
    // 画面で変えたところだけを本体で当てはめてもらう（読み込んだ時点の内容を一緒に送る）。
    // 辞書を開いている間に自動学習や辞書共有で増えた言葉を消さないため
    const sent = structuredClone({
      replacements: dictData.replacements || {},
      snippets: dictData.snippets || {},
      hotwords: dictData.hotwords || [],
      fillers: dictData.fillers || [],
    });
    try {
      await api("/api/dict", { ...sent, base: dictBase || undefined });
      // 次の保存では、いま送った内容からの変更だけを送る。
      // ほかで増えた言葉は画面に無くても「くらべる元」にも無いので、消したことにはならない
      dictBase = sent;
      st.classList.remove("err-text");
      const msg = "✓ 保存しました";
      st.textContent = msg;
      clearTimeout(dictSaveStateTimer);
      dictSaveStateTimer = setTimeout(() => { if (st.textContent === msg) st.textContent = ""; }, 2500);
    } catch (e) {
      st.textContent = "保存できませんでした";
      st.classList.add("err-text");
      toast(e.message, "err");
    }
  }

  // 定型文: 合言葉だけを言うと、登録した文を入れる
  function renderSnippets() {
    updateDictCounts();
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
      row.innerHTML = `<input class="rep-dst snip-k" title="合言葉" aria-label="合言葉"><span class="muted">→</span>
        <textarea class="inp snip-b" rows="1" title="入れる文" aria-label="入れる文"></textarea>
        <button type="button" class="icon-x" title="消す" aria-label="${esc(key)} を消す">×</button>`;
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
        const prev = structuredClone(dictData);
        delete dictData.snippets[key];
        changed(false, "snip");
        toastAction(`定型文「${key}」を消しました`, "元に戻す", () => {
          dictData = prev;
          changed(false, "snip");
        });
      });
      list.appendChild(row);
    }
  }

  function renderDict() {
    renderReplacements();
    renderSnippets();
    updatePreview();
    renderFillerChips();
  }

  function renderChips(sel, arr, onRemove) {
    const box = $(sel);
    if (!box) return;
    box.innerHTML = "";
    for (const w of arr || []) {
      const span = document.createElement("span");
      span.className = "chip";
      span.innerHTML = `${esc(w)} <button type="button" title="削除" aria-label="${esc(w)} を削除">×</button>`;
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
    changed(false, "rep");
    $("#rep-dst").focus();
  });
  $("#btn-fil-add").addEventListener("click", () => {
    const w = $("#fil-in").value.trim();
    if (!w) return;
    if (!dictData.fillers.includes(w)) dictData.fillers.push(w);
    $("#fil-in").value = "";
    changed(false, "fil");
  });
  $("#btn-fil-reset").addEventListener("click", async () => {
    const ok = await askConfirm(
      "言いよどみを初期一覧に戻します",
      "いま登録されている「言いよどみ」を初期の一覧に戻します。\nよろしいですか？",
      "戻す", "やめる");
    if (!ok) return;
    const prev = structuredClone(dictData);
    dictData.fillers = [...(dictData.default_fillers || [])];
    changed(false, "fil");
    toastAction("言いよどみを初期一覧に戻しました", "元に戻す", () => {
      dictData = prev;
      changed(false, "fil");
    });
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
  for (const [inp, btn] of [["#rep-dst", "#btn-rep-add"], ["#rep-src", "#btn-rep-add"], ["#fil-in", "#btn-fil-add"]]) {
    $(inp).addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.isComposing) $(btn).click();
    });
  }

  // ためし変換は本体に頼む（本番と同じ決まりで変換するため。かなの言い方はカタカナの語にも効く）
  let previewSeq = 0;
  let previewTimer = null;
  function updatePreview() {
    const sample = $("#rep-test-in").value;
    const outEl = $("#rep-test-out");
    const seq = ++previewSeq;
    clearTimeout(previewTimer);
    if (!sample) {
      outEl.textContent = "（結果）";
      outEl.classList.add("is-empty");
      return;
    }
    previewTimer = setTimeout(async () => {
      try {
        const r = await api("/api/dict/preview", { text: sample, replacements: dictData.replacements || {} });
        if (seq !== previewSeq) return;
        outEl.textContent = r.text;
        outEl.classList.remove("is-empty");
      } catch (e) {
        if (seq !== previewSeq) return;
        outEl.textContent = `変換できませんでした（${e.message}）`;
        outEl.classList.add("is-empty");
      }
    }, 150);
  }

  // ---- Settings ----
  var settingsLoaded = false;
  var settingsLoading = false;
  function syncSettingsDeps() {
    const isHold = ($('input[name="hotkey_mode"]:checked') || {}).value === "hold";
    $("#double-tap-row").hidden = !isHold;
    $("#set-auto-stop").disabled = isHold;
    $("#auto-stop-note").hidden = !isHold;
    $("#silence-sec-row").hidden = isHold || !$("#set-auto-stop").checked;
    $("#overlay-sub-fields").hidden = !$("#set-overlay").checked;
    $("#auto-learn-row").hidden = !$("#set-learn-edits").checked;
  }

  async function loadSettings() {
    settingsLoading = true;
    try { await loadSettingsInner(); } catch (e) { toast(e.message, "err"); } finally { settingsLoading = false; }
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
    $("#set-auto-stop").checked = !!s.auto_stop_on_silence;
    $("#set-silence-sec").value = s.silence_stop_sec;
    const cancelKey = s.cancel_key || "esc";
    $("#set-cancel-key").textContent = friendlyKey(cancelKey);
    $("#btn-reset-cancel").hidden = cancelKey.trim().toLowerCase() === "esc";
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
    $("#set-retention").value = s.retention_policy || "forever";
    $("#set-privacy-guard").checked = s.privacy_guard !== false;
    $("#set-startup").checked = !!s.startup_enabled;
    $("#set-strip-period").checked = !!s.strip_trailing_period;
    $("#set-fillers").checked = !!s.remove_fillers;
    $("#set-undo-cmd").checked = !!s.undo_voice_command;
    $("#set-keep-mic").checked = !!s.keep_mic_open;
    $("#set-overlay-pin").checked = !!s.overlay_pinned;
    $("#set-mute-other").checked = !!s.mute_other_audio;
    $$('input[name="overlay_place"]').forEach((r) => { r.checked = r.value === (s.overlay_place || "bottom"); });
    $("#set-overlay-pin").disabled = !s.overlay_pinned;
    $("#set-learn-edits").checked = !!s.learn_from_edits;
    $("#set-auto-learn").value = s.auto_learn_after_count;
    $("#set-restore-cb").checked = !!s.restore_clipboard;
    $("#set-beep").checked = !!s.beep_enabled;
    $("#set-overlay").checked = !!s.show_overlay;
    $("#set-servers").value = (s.server_urls || []).join("\n");
    serverNames = { ...(s.server_names || {}) };
    serverInfo = { ...(s.server_info || {}) };
    serverKeySet = { ...(s.server_key_set || {}) };
    serverAuthFailed = new Set(s.server_auth_failed || []);
    preferredServer = s.preferred_server || "";
    Object.keys(serverNames).forEach((u) => userNamed.add(u));
    renderFound(savedAsFound());
    const placeVal = s.recognition_place || "local";
    $$('input[name="rec_place"]').forEach((r) => { r.checked = r.value === placeVal; });
    $$('input[name="local_model"]').forEach((r) => { r.checked = r.value === (s.local_model || "haas-ja-v1.0"); });
    $("#local-model-fields").hidden = placeVal === "server";
    $("#server-fields").hidden = placeVal !== "server";
    $("#set-local-fb").checked = !!s.local_fallback;
    if (placeVal === "server" && !searchedOnce) findServers();
    renderLocalModels(s.local_models || [], s.local_setup || null);
    if (s.local_setup && s.local_setup.running) pollLocalSetup();
    renderServerModelBox();
    $$('input[name="dict_share"]').forEach((r) => { r.checked = r.value === (s.dict_share === "server" ? "server" : ""); });
    $("#set-dict-name").value = s.dict_share_name || "shared";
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
    syncSettingsDeps();
    settingsLoaded = true;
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
    const name = (target && (findServerNameByUrl(target) || (info && info.name) || ipOf(target))) || "別のパソコン";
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
          ? `${meta.name}（別のパソコン）の AI を使う（おすすめ）`
          : "別のパソコンの AI を使う（Mac など・おすすめ）";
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
        el.textContent = `${meta.name} で AI で整える機能がオンになっていません（そのパソコンの設定でオンにすると使えます）`;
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
      ? "話した文を、別のパソコン（Mac など）の中にある AI で整えます。音声も文字も、外部の会社には送りません。"
      : "話した文を外部の会社の AI に送って、句読点や誤変換・言い直しを整えます。送るのは文字だけで、音声は送りません。";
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

  // 次に押したキーの結果を待つ（本体の読み取りは 10 秒で時間切れ）。結果は key_capture.result、来なければ "timeout"
  async function waitForKeyCapture(field, before, startSeq) {
    for (let i = 0; i < 22; i++) {
      await sleep(500);
      try {
        const s = await api("/api/state?header_only=1");
        const kc = s.key_capture;
        if (kc && typeof kc.seq === "number" && startSeq !== null) {
          if (kc.seq !== startSeq) return kc.result || "timeout";
        } else if ((s[field] || "") !== (before || "")) {
          return "saved";   // 結果を返さない古い本体
        }
      } catch {}
    }
    return "timeout";
  }

  async function captureKey(btn, apiPath, field, promptMsg, beforeOverride = null) {
    const origLabel = btn.textContent;
    btn.disabled = true;
    btn.classList.add("is-capturing");
    btn.textContent = "キーを押してください…";
    try {
      const s = await api("/api/state?header_only=1");
      const before = beforeOverride === null ? (s[field] || "") : beforeOverride;
      const startSeq = s.key_capture && typeof s.key_capture.seq === "number" ? s.key_capture.seq : null;
      await api(apiPath, {});
      toast(promptMsg);
      const result = await waitForKeyCapture(field, before, startSeq);
      const [msg, kind] = Logic.keyCaptureMessage(result);
      toast(msg, kind);
      await loadSettings();
      if (result === "saved") await loadHeader();
    } catch (e) {
      toast(e.message, "err");
    } finally {
      btn.textContent = origLabel;
      btn.disabled = false;
      btn.classList.remove("is-capturing");
    }
  }

  $("#btn-cap-hk").addEventListener("click", () => captureKey(
    $("#btn-cap-hk"), "/api/capture_hotkey", "hotkey",
    "割り当てたいキー／マウスボタンを押してください（Esc で中止）"));
  $("#btn-cap-hk2").addEventListener("click", () => captureKey(
    $("#btn-cap-hk2"), "/api/capture_extra_hotkey", "hotkey_extra",
    "もう 1 つの録音キーにしたいキー／マウスボタンを押してください（Esc で中止）"));
  $("#btn-clr-hk2").addEventListener("click", async () => {
    try {
      await api("/api/clear_extra_hotkey", {});
      toast("もう 1 つの録音キーを外しました");
      loadSettings();
      loadHeader();
    } catch (e) { toast(e.message, "err"); }
  });
  $("#btn-cap-ai").addEventListener("click", () => captureKey(
    $("#btn-cap-ai"), "/api/capture_ai_hotkey", "ai_hotkey",
    "10 秒以内に割り当てたいキーを押してください（Esc で中止）", currentAiHotkey));
  // やめるキーも、ほかのキーと同じく押して選ぶ（Esc は中止に使うので「Esc に戻す」で戻す）
  $("#btn-cap-cancel").addEventListener("click", () => captureKey(
    $("#btn-cap-cancel"), "/api/capture_cancel_key", "cancel_key",
    "録音をやめるキーにしたいキーを押してください（Esc で中止）"));
  $("#btn-reset-cancel").addEventListener("click", async () => {
    try {
      await api("/api/reset_cancel_key", {});
      toast("やめるキーを Esc に戻しました");
      await loadSettings();
      loadHeader();
    } catch (e) { toast(e.message, "err"); }
  });
  $("#btn-clr-ai").addEventListener("click", async () => {
    try {
      await api("/api/clear_ai_hotkey", {});
      currentAiHotkey = "";
      toast("AI 整形キーを外しました");
      await loadSettings();
      updateManualAiKeyVisibility();
    } catch (e) { toast(e.message, "err"); }
  });

  async function saveSettings(quiet = false, extra = {}) {
    if (!settingsLoaded) return;
    const modeEl = $('input[name="hotkey_mode"]:checked');
    await api("/api/settings", {
      hotkey_mode: modeEl ? modeEl.value : "toggle",
      double_tap_handsfree: $("#set-double-tap").checked,
      mic_gain_db: parseFloat($("#set-mic-gain").value || "0"),
      retention_policy: $("#set-retention").value || "forever",
      privacy_guard: $("#set-privacy-guard").checked,
      auto_stop_on_silence: $("#set-auto-stop").checked,
      silence_stop_sec: parseFloat($("#set-silence-sec").value || "1.8"),
      max_duration_sec: parseInt($("#set-max-sec").value || "120", 10),
      microphone: $("#set-mic").value,
      startup_enabled: $("#set-startup").checked,
      strip_trailing_period: $("#set-strip-period").checked,
      remove_fillers: $("#set-fillers").checked,
      undo_voice_command: $("#set-undo-cmd").checked,
      keep_mic_open: $("#set-keep-mic").checked,
      overlay_pinned: $("#set-overlay-pin").checked,
      mute_other_audio: $("#set-mute-other").checked,
      overlay_place: ($('input[name="overlay_place"]:checked') || {}).value || "bottom",
      learn_from_edits: $("#set-learn-edits").checked,
      auto_learn_after_count: parseInt($("#set-auto-learn").value || "2", 10),
      restore_clipboard: $("#set-restore-cb").checked,
      beep_enabled: $("#set-beep").checked,
      show_overlay: $("#set-overlay").checked,
      server_urls: $("#set-servers").value,
      server_names: Object.fromEntries(serverLines().filter((u) => serverNames[u]).map((u) => [u, serverNames[u]])),
      preferred_server: serverLines().includes(preferredServer) ? preferredServer : "",
      recognition_place: ($('input[name="rec_place"]:checked') || {}).value || "local",
      local_model: selectedLocalModel(),
      local_fallback: $("#set-local-fb").checked,
      dict_share: dictShareValue(),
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
    if (!quiet) toast("設定を保存しました（すぐに反映されます）");
    loadHeader();
  }
  // 設定は、変えたらすぐ保存する（「保存」ボタンの押し忘れで戻らないように）
  let settingsTimer = null;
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
    if (settingsLoading || !settingsLoaded) return;
    syncSettingsDeps();
    // サーバーの一覧・名前・アドレス・モデル切替の欄は、それぞれ自分で通信している
    if (e.target.closest("#found-servers") || e.target.closest("#server-model-box") || e.target.id === "set-servers") return;
    clearTimeout(settingsTimer);
    settingsTimer = setTimeout(async () => {
      try {
        await saveSettings(true);
        noteSaved("✓ 保存しました");
        if (e.target.name === "rec_place" || e.target.name === "hotkey_mode") {
          setTimeout(loadHeader, 400);
        }
      } catch (err) {
        noteSaved(`保存できませんでした: ${err.message}`, true);
        toast(err.message, "err");
      }
    }, 300);
  });

  // ---- Global keyboard shortcuts (/ to search, Esc to clear search) ----
  document.addEventListener("keydown", (e) => {
    if (e.isComposing || e.ctrlKey || e.metaKey || e.altKey) return;
    if (document.querySelector("dialog[open]") || ($("#update-overlay") && !$("#update-overlay").hidden)) return;
    const ae = document.activeElement;
    if (ae && (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA" || ae.tagName === "SELECT" || ae.isContentEditable)) return;
    if (e.key === "/") {
      if (!$("#view-history").hidden) { e.preventDefault(); $("#hist-search").focus(); }
      else if (!$("#view-dict").hidden && !$("#dtab-rep").hidden) { e.preventDefault(); $("#rep-filter").focus(); }
    }
  });
  for (const [sel, refresh] of [["#hist-search", renderHistory], ["#rep-filter", renderReplacements]]) {
    const inp = $(sel);
    if (!inp) continue;
    inp.addEventListener("keydown", (e) => {
      if (e.key !== "Escape") return;
      if (inp.value) {
        e.preventDefault();
        inp.value = "";
        refresh();
      } else {
        inp.blur();
      }
    });
  }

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
  setDetailEmpty(true);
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
