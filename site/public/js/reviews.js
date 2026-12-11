// The review board and the form under it.
(function () {
  "use strict";
  var p = window.p0und;
  var board = document.getElementById("board");
  var pager = document.getElementById("pager");
  var pageOf = document.getElementById("page-of");
  var newer = document.getElementById("newer");
  var older = document.getElementById("older");
  var form = document.getElementById("review-form");
  var message = document.getElementById("form-message");
  var send = document.getElementById("send");
  var bodyField = document.getElementById("body");
  var count = document.getElementById("count");

  var page = 1;
  var pages = 1;
  var token = "";
  var widget = null;
  var sending = false;

  // ------------------------------------------------------------- board

  function show(data) {
    page = data.page;
    pages = data.pages;
    board.textContent = "";
    if (data.count === 0) {
      board.appendChild(p.el("p", "dim", "No reviews yet. Yours could be the first."));
    } else {
      board.appendChild(p.summaryLine(data));
      data.reviews.forEach(function (review) {
        board.appendChild(p.reviewCard(review));
      });
    }
    pager.hidden = pages <= 1;
    pageOf.textContent = "Page " + page + " of " + pages;
    newer.disabled = page <= 1;
    older.disabled = page >= pages;
  }

  function load(wanted) {
    fetch("/api/reviews?page=" + wanted, { headers: { Accept: "application/json" } })
      .then(function (response) {
        if (!response.ok) throw new Error("status " + response.status);
        return response.json();
      })
      .then(show)
      .catch(function () {
        board.textContent = "";
        board.appendChild(p.el("p", "message bad", "The reviews could not be loaded. Try again in a moment."));
      });
  }

  newer.addEventListener("click", function () {
    if (page > 1) load(page - 1);
  });
  older.addEventListener("click", function () {
    if (page < pages) load(page + 1);
  });
  load(1);

  // -------------------------------------------------------------- form

  function say(text, bad) {
    message.textContent = text;
    message.className = bad ? "message bad" : "message";
    message.hidden = false;
  }

  function ready() {
    send.disabled = sending || token === "";
  }

  bodyField.addEventListener("input", function () {
    count.textContent = String(Array.from(bodyField.value).length);
  });

  // The spam check. Its answer can be used once, so the box is reset after
  // every try.
  function drawCheck(sitekey) {
    var tries = 0;
    (function wait() {
      if (window.turnstile && window.turnstile.render) {
        widget = window.turnstile.render("#check", {
          sitekey: sitekey,
          action: "review",
          theme: "dark",
          callback: function (answer) {
            token = answer;
            ready();
          },
          "expired-callback": function () {
            token = "";
            ready();
          },
          "error-callback": function () {
            token = "";
            ready();
            say("The check could not load. Reload the page and try again.", true);
          },
        });
      } else if (tries++ < 100) {
        setTimeout(wait, 100);
      } else {
        say("The check could not load. Reload the page and try again.", true);
      }
    })();
  }

  fetch("/api/config", { headers: { Accept: "application/json" } })
    .then(function (response) {
      return response.json();
    })
    .then(function (config) {
      if (config && config.sitekey) drawCheck(config.sitekey);
    })
    .catch(function () {
      say("The form could not be set up. Reload the page and try again.", true);
    });

  form.addEventListener("submit", function (event) {
    event.preventDefault();
    if (sending) return;
    var picked = form.querySelector('input[name="rating"]:checked');
    var name = form.elements.name.value.trim();
    var body = bodyField.value.trim();
    if (!name) return say("Add a name.", true);
    if (!picked) return say("Pick 1 to 5.", true);
    if (Array.from(body).length < 10) return say("Say a little more about it.", true);
    if (!token) return say("Tick the check under the form first.", true);

    sending = true;
    ready();
    fetch("/api/reviews", {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify({ name: name, rating: Number(picked.value), body: body, token: token }),
    })
      .then(function (response) {
        return response
          .json()
          .catch(function () {
            return {};
          })
          .then(function (data) {
            return { ok: response.ok, data: data };
          });
      })
      .then(function (result) {
        if (result.ok) {
          form.reset();
          count.textContent = "0";
          say("Thank you. Your review will show here once it has been read.", false);
        } else {
          say(result.data.error || "That did not work. Try again.", true);
        }
      })
      .catch(function () {
        say("That did not work. Check your connection and try again.", true);
      })
      .then(function () {
        sending = false;
        token = "";
        if (widget !== null && window.turnstile) window.turnstile.reset(widget);
        ready();
      });
  });
})();
