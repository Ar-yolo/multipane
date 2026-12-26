(function () {
  'use strict';

  /* ---------- 移动端导航 ---------- */
  var navToggle = document.getElementById('navToggle');
  var nav = document.getElementById('primaryNav');
  if (navToggle && nav) {
    var setNav = function (open) {
      nav.classList.toggle('is-open', open);
      navToggle.setAttribute('aria-expanded', open ? 'true' : 'false');
      navToggle.setAttribute('aria-label', open ? '关闭导航菜单' : '打开导航菜单');
    };
    navToggle.addEventListener('click', function () {
      setNav(!nav.classList.contains('is-open'));
    });
    nav.addEventListener('click', function (e) {
      if (e.target.closest('a')) setNav(false);
    });
    document.addEventListener('keydown', function (e) {
      if (e.key === 'Escape' && nav.classList.contains('is-open')) {
        setNav(false);
        navToggle.focus();
      }
    });
  }

  /* ---------- 复制 SHA-256 ---------- */
  function legacyCopy(text) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.top = '-1000px';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    var ok = false;
    try {
      ok = document.execCommand('copy');
    } catch (err) {
      ok = false;
    }
    document.body.removeChild(ta);
    return ok;
  }

  function selectNode(el) {
    var range = document.createRange();
    range.selectNodeContents(el);
    var sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }

  var copyButtons = document.querySelectorAll('[data-copy]');
  Array.prototype.forEach.call(copyButtons, function (btn) {
    var timer = null;
    var flash = function (label, ms) {
      if (timer) clearTimeout(timer);
      btn.textContent = label;
      btn.disabled = true;
      timer = setTimeout(function () {
        btn.textContent = '复制';
        btn.disabled = false;
      }, ms);
    };
    btn.addEventListener('click', function () {
      var target = document.querySelector(btn.getAttribute('data-copy'));
      if (!target) return;
      var text = target.textContent.trim();
      var fallback = function () {
        if (legacyCopy(text)) {
          flash('已复制', 1600);
        } else {
          selectNode(target);
          flash('请手动复制', 2600);
        }
      };
      if (navigator.clipboard && window.isSecureContext) {
        navigator.clipboard.writeText(text).then(
          function () { flash('已复制', 1600); },
          fallback
        );
      } else {
        fallback();
      }
    });
  });

  /* ---------- 图片预览 Lightbox ---------- */
  var lightbox = document.getElementById('lightbox');
  var cards = Array.prototype.slice.call(document.querySelectorAll('[data-gallery]'));
  if (lightbox && cards.length) {
    var img = document.getElementById('lightboxImg');
    var caption = document.getElementById('lightboxCaption');
    var counter = document.getElementById('lightboxCount');
    var closeBtn = lightbox.querySelector('[data-lb-close]');
    var prevBtn = lightbox.querySelector('[data-lb-prev]');
    var nextBtn = lightbox.querySelector('[data-lb-next]');
    var current = 0;
    var opener = null;

    var render = function (index) {
      current = (index + cards.length) % cards.length;
      var card = cards[current];
      var thumb = card.querySelector('img');
      img.src = card.getAttribute('data-full');
      img.alt = thumb ? thumb.alt : '';
      caption.textContent = card.getAttribute('data-caption') || '';
      counter.textContent = (current + 1) + ' / ' + cards.length;
    };

    var openAt = function (index, trigger) {
      opener = trigger || document.activeElement;
      render(index);
      if (typeof lightbox.showModal === 'function') {
        lightbox.showModal();
        document.body.classList.add('lb-open');
      } else {
        window.open(cards[index].getAttribute('data-full'), '_blank', 'noopener');
      }
    };

    var close = function () {
      if (lightbox.open) lightbox.close();
    };

    cards.forEach(function (card, index) {
      card.addEventListener('click', function () {
        openAt(index, card);
      });
    });

    closeBtn.addEventListener('click', close);
    prevBtn.addEventListener('click', function () { render(current - 1); });
    nextBtn.addEventListener('click', function () { render(current + 1); });

    lightbox.addEventListener('close', function () {
      document.body.classList.remove('lb-open');
      img.removeAttribute('src');
      if (opener && typeof opener.focus === 'function') opener.focus();
    });

    lightbox.addEventListener('keydown', function (e) {
      if (e.key === 'ArrowLeft') {
        e.preventDefault();
        render(current - 1);
      } else if (e.key === 'ArrowRight') {
        e.preventDefault();
        render(current + 1);
      }
    });

    lightbox.addEventListener('click', function (e) {
      if (e.target === lightbox) close();
    });
  }
})();
