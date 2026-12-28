const TITLES = {
  en: 'Pulso: native WhatsApp client for Linux',
  pt: 'Pulso: cliente nativo de WhatsApp para Linux',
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
  document.title = TITLES[lang];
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

const amps = [5, 9, 14, 8, 18, 24, 16, 10, 20, 26, 15, 7, 12, 22, 17, 9, 6, 13, 21, 25, 14, 8, 11, 18, 10, 6, 9, 5, 7, 4];
document.getElementById('bars').innerHTML = amps
  .map((h, i) => `<rect x="${i * 5}" y="${14 - h / 2}" width="3" height="${h}" rx="1.5"${i < 12 ? ' class="played"' : ''}/>`)
  .join('');

fetch(`https://api.github.com/repos/${REPO}/releases/latest`)
  .then(async res => {
    const note = document.getElementById('release-note');
    if (res.status === 404) {
      document.getElementById('download').classList.remove('primary');
      setText(note,
        'For Linux x86_64. The first packaged release is not out yet, so for now build from source.',
        'Para Linux x86_64. A primeira versão empacotada ainda não saiu; por enquanto, compile do código.');
      return;
    }
    if (!res.ok) return;
    const release = await res.json();
    const asset = release.assets.find(a => a.name.endsWith('-x86_64.AppImage'));
    if (!asset) return;
    const link = document.getElementById('download');
    link.href = asset.browser_download_url;
    setText(link, `Download ${release.tag_name}`, `Baixar ${release.tag_name}`);
  })
  .catch(() => {});
