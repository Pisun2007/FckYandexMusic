<div align="center">

<h1><img src="assets/FckYandex_icon.png" width="44" height="44" align="absmiddle" alt="FckYandex"> FckYandex</h1>

**Нативный музыкальный плеер для Windows на Rust и Blood**

[![Release](https://img.shields.io/badge/release-v1.0.0-f43f5e?style=flat-square)](https://github.com/Pisun2007/FckYandexMusic/releases)
[![Windows](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0ea5e9?style=flat-square)](#установка)
[![Blood](https://img.shields.io/badge/Blood-0.0.30-dc2626?style=flat-square&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0iI2ZmZmZmZiI%2BPHBhdGggZD0iTTEyIDIuMkMxMiAyLjIgNSAxMC4xIDUgMTVhNyA3IDAgMCAwIDE0IDBjMC00LjktNy0xMi44LTctMTIuOHoiLz48L3N2Zz4%3D)](https://github.com/anomalyco/blood)
[![License](https://img.shields.io/badge/license-MIT-8b5cf6?style=flat-square)](LICENSE)
[![VirusTotal](https://img.shields.io/badge/VirusTotal-scan-394EFF?style=flat-square&logo=virustotal&logoColor=white)](https://www.virustotal.com/gui/file-analysis/YjVkNmU5YWM1ZWQ0MWM4YWZjZGFjNjIyZTQ0N2UwMWI6MTc5ODkwOTU4Mw==)

[Скачать](https://github.com/Pisun2007/FckYandexMusic/releases) · [Установка](#установка) · [Лицензия](LICENSE)

</div>

---

Неофициальный клиент, который работает на основе API Яндекс Музыки, но полностью переписан на **Rust** и **[Blood](https://github.com/anomalyco/blood)** без браузерного движка внутри.

- **Нативные модули на [Blood](https://github.com/anomalyco/blood)** — парсинг караоке и текстов, фильтрация/скоринг «Моей волны» и расчёт waveform вынесены в 3 лёгкие DLL (`fck_lyrics.dll`, `fck_wave_core.dll`, `fck_dsp.dll`).

- **Без цензуры (не все треки)** — используется каталог [FckCensor](https://github.com/Hazzz895/FckCensor) для замены зацензуренных версий треков и обложек (можно отключить в настройках).
- **Дизайн** — за основу интерфейса взят [SoundCloud-Desktop](https://github.com/zxcloli666/SoundCloud-Desktop).
- **Тексты и караоке** — подтягиваются с внешних источников (LRCLIB, Genius, lyrics.ovh).
- **Подписка Плюс не требуется** — работает с обычным аккаунтом Яндекс Музыки, без платной подписки.
- **Перенос плейлиста из Яндекс Музыки** — можно портировать ваш плейлист по ссылке прямо в приложение.
- **Минимум мусора** — ничего лишнего в интерфейсе и на диске, только музыка.
- **Минимум ресурсов** — вне трея ~109 МБ ОЗУ, при сворачивании в трей падает до ~2,9 МБ (0% ЦП).

> Приложение всё ещё сырое — о всех багах и идеях по улучшению пишите в [Issues](https://github.com/Pisun2007/FckYandexMusic/issues).

## Интерфейс

<p align="center">
  <img src="https://github.com/user-attachments/assets/1ee21588-9362-4ff0-ade1-5540f1feb201" alt="Главная и очередь" width="100%">
</p>

<table>
  <tr>
    <td align="center" width="50%">
      <img src="https://github.com/user-attachments/assets/14c677d5-e806-47d2-8c98-0b5f43a611c6" alt="Караоке на главной" width="100%"><br>
      <sub>Караоке на главной</sub>
    </td>
    <td align="center" width="50%">
      <img src="https://github.com/user-attachments/assets/d43ff9d1-5ba4-4611-b285-35254f05b3d0" alt="Полноэкранный плеер" width="100%"><br>
      <sub>Полноэкранный плеер</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="https://github.com/user-attachments/assets/1e5fb575-c44e-4bd3-9bd4-8f846a998020" alt="Сохранённое" width="100%"><br>
      <sub>Сохранённое</sub>
    </td>
    <td align="center" width="50%">
      <img src="https://github.com/user-attachments/assets/c8495f9e-7f6e-474c-bdc1-4fc894b548f3" alt="Не нравится" width="100%"><br>
      <sub>Не нравится</sub>
    </td>
  </tr>
</table>

## Потребление памяти

<p align="center">
  <img src="assets/ram_usage.svg?v=109" alt="Потребление ОЗУ — вне трея и в трее" width="100%">
</p>

## Благодарности

- [FckCensor](https://github.com/Hazzz895/FckCensor) — база для снятия цензуры с треков.
- [SoundCloud-Desktop](https://github.com/zxcloli666/SoundCloud-Desktop) — основа дизайна и фоновые темы.

## Установка

1. Скачайте **`FckYandexSetup.exe`** со страницы [Releases](https://github.com/Pisun2007/FckYandexMusic/releases) ([VirusTotal](https://www.virustotal.com/gui/file-analysis/YjVkNmU5YWM1ZWQ0MWM4YWZjZGFjNjIyZTQ0N2UwMWI6MTc5ODkwOTU4Mw==)).
2. При первом запуске вставьте свой OAuth-токен Яндекс Музыки (внутри приложения вложена инструкция).

## Сборка и лицензия

В репозитории опубликован только исходный код приложения (`src/`, `ui/`, `assets/`); файлы сборки, установщика и исходники модулей Blood не публикуются для сохранения стабильности.

Лицензия — **[MIT](LICENSE)** (разрешены правки, форки и распространение).  
Правила баг-репортов и PR — [CONTRIBUTING.md](CONTRIBUTING.md) · Безопасность — [SECURITY.md](SECURITY.md).

---

<p align="center">
  <a href="https://www.donationalerts.com/r/piska2222222">
    <img src="https://www.google.com/s2/favicons?domain=donationalerts.com&sz=64" width="22" height="22" align="absmiddle" alt="DonationAlerts">
    <strong>Задонатить нищему бомжу</strong>
  </a>
</p>
