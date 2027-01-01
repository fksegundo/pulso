const TITLES = {
  en: 'Pulso: native WhatsApp & Telegram client for Linux, Windows & macOS',
  pt: 'Pulso: cliente nativo de WhatsApp e Telegram para Linux, Windows e macOS',
};
const REPO = 'fksegundo/pulso';
let lang = 'en';

const texts = [...document.querySelectorAll('[data-pt]')];
const labels = [...document.querySelectorAll('[data-pt-label]')];
const alts = [...document.querySelectorAll('[data-pt-alt]')];
texts.forEach(el => { el.dataset.en = el.textContent; });
labels.forEach(el => { el.dataset.enLabel = el.getAttribute('aria-label'); });
alts.forEach(el => { el.dataset.enAlt = el.alt; });

function setLang(next) {
  lang = next;
  document.documentElement.lang = lang === 'pt' ? 'pt-BR' : 'en';
  const pageTitle = document.body.dataset[lang === 'pt' ? 'titlePt' : 'titleEn'];
  document.title = pageTitle || TITLES[lang];
  texts.forEach(el => { el.textContent = el.dataset[lang]; });
  labels.forEach(el => el.setAttribute('aria-label', el.dataset[`${lang}Label`]));
  alts.forEach(el => { el.alt = el.dataset[`${lang}Alt`]; });
  document.querySelectorAll('[data-lang]').forEach(b => b.setAttribute('aria-pressed', b.dataset.lang === lang));
}

function setText(el, en, pt) {
  Object.assign(el.dataset, { en, pt });
  el.textContent = el.dataset[lang];
}

let saved = null;
try { saved = localStorage.getItem('pulso-lang'); } catch {}
setLang(saved === 'en' || saved === 'pt' ? saved : navigator.language.toLowerCase().startsWith('pt') ? 'pt' : 'en');

document.querySelectorAll('[data-lang]').forEach(b => b.addEventListener('click', () => {
  setLang(b.dataset.lang);
  try { localStorage.setItem('pulso-lang', lang); } catch {}
}));

document.querySelectorAll('.copy').forEach(b => b.addEventListener('click', async () => {
  try {
    await navigator.clipboard.writeText(b.parentElement.querySelector('code').textContent);
    b.textContent = lang === 'pt' ? 'Copiado' : 'Copied';
  } catch {
    b.textContent = lang === 'pt' ? 'Falhou' : 'Failed';
  }
  setTimeout(() => { b.textContent = b.dataset[lang]; }, 1600);
}));

const bars = document.getElementById('bars');
if (bars) {
  const amps = [5, 9, 14, 8, 18, 24, 16, 10, 20, 26, 15, 7, 12, 22, 17, 9, 6, 13, 21, 25, 14, 8, 11, 18, 10, 6, 9, 5, 7, 4];
  bars.innerHTML = amps
    .map((h, i) => `<rect x="${i * 5}" y="${14 - h / 2}" width="3" height="${h}" rx="1.5"${i < 12 ? ' class="played"' : ''}/>`)
    .join('');
}

const downloadLink = document.getElementById('download');
const downloadLinuxTar = document.getElementById('download-linux-tar');
const downloadWinExe = document.getElementById('download-win-exe');
const downloadWinZip = document.getElementById('download-win-zip');
const downloadMacDmg = document.getElementById('download-mac-dmg');
const downloadMacTar = document.getElementById('download-mac-tar');

if (downloadLink || downloadWinExe || downloadMacDmg) {
  fetch(`https://api.github.com/repos/${REPO}/releases/latest`)
    .then(async res => {
      const note = document.getElementById('release-note');
      if (res.status === 404) {
        if (downloadLink) downloadLink.classList.remove('primary');
        if (note) {
          setText(note,
            'For Linux, Windows and macOS. The first packaged release is not out yet, so for now build from source.',
            'Para Linux, Windows e macOS. A primeira versão empacotada ainda não saiu; por enquanto, compile do código.');
        }
        return;
      }
      if (!res.ok) return;
      const release = await res.json();
      const assets = Array.isArray(release.assets) ? release.assets : [];
      const tag = release.tag_name || '';

      const bindAsset = (el, pred, enLabel, ptLabel) => {
        if (!el) return;
        const found = assets.find(a => a && typeof a.name === 'string' && pred(a.name));
        if (!found) return;
        el.href = found.browser_download_url;
        if (enLabel && ptLabel) setText(el, enLabel, ptLabel);
      };

      bindAsset(downloadLink, n => n.endsWith('-x86_64.AppImage'), `Download AppImage (${tag})`, `Baixar AppImage (${tag})`);
      bindAsset(downloadLinuxTar, n => n.includes('linux') && n.endsWith('.tar.gz'), `Download Linux .tar.gz (${tag})`, `Baixar .tar.gz Linux (${tag})`);
      bindAsset(downloadWinExe, n => n.endsWith('-setup.exe'), `Download Windows Setup (${tag})`, `Baixar Instalador Windows (${tag})`);
      bindAsset(downloadWinZip, n => n.includes('windows') && n.endsWith('.zip'), `Or download portable .zip (${tag})`, `Ou baixe o .zip portátil (${tag})`);
      bindAsset(downloadMacDmg, n => n.endsWith('.dmg'), `Download macOS DMG (${tag})`, `Baixar DMG macOS (${tag})`);
      bindAsset(downloadMacTar, n => n.includes('macos') && n.endsWith('.tar.gz'), `Or download macOS .tar.gz (${tag})`, `Ou baixe o .tar.gz macOS (${tag})`);
    })
    .catch(() => {});
}

const downloadCli = document.getElementById('download-cli');
if (downloadCli) {
  fetch(`https://api.github.com/repos/${REPO}/releases?per_page=10`)
    .then(async res => {
      if (!res.ok) return;
      const releases = await res.json();
      const rel = releases.find(r => typeof r.tag_name === 'string' && r.tag_name.startsWith('cli-v'));
      const asset = rel && rel.assets.find(a => a.name.startsWith('pulso-cli-') && a.name.endsWith('.tar.gz'));
      if (!asset) return;
      downloadCli.href = asset.browser_download_url;
      setText(downloadCli, `Download ${rel.tag_name}`, `Baixar ${rel.tag_name}`);
    })
    .catch(() => {});
}
