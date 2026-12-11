// The owner's page: read the reviews that are waiting, then show or delete
// each one. Every request carries the admin key; the server checks it.
(function () {
  "use strict";
  var p = window.p0und;
  var STORE = "p0und-admin-key";
  var locked = document.getElementById("locked");
  var open = document.getElementById("open");
  var keyForm = document.getElementById("key-form");
  var keyField = document.getElementById("key");
  var keyMessage = document.getElementById("key-message");
  var list = document.getElementById("list");
  var listMessage = document.getElementById("list-message");
  var heading = document.getElementById("heading");
  var showing = "pending";

  function key() {
    try {
      return window.localStorage.getItem(STORE) || "";
    } catch (e) {
      return "";
    }
  }

  function remember(value) {
    try {
      if (value) window.localStorage.setItem(STORE, value);
      else window.localStorage.removeItem(STORE);
    } catch (e) {
      /* A browser that keeps nothing asks for the key each time. */
    }
  }

  function lock(why) {
    remember("");
    open.hidden = true;
    locked.hidden = false;
    keyMessage.hidden = !why;
    keyMessage.textContent = why || "";
    keyField.value = "";
  }

  function api(method, path) {
    return fetch(path, {
      method: method,
      headers: { Authorization: "Bearer " + key(), Accept: "application/json" },
      cache: "no-store",
    }).then(function (response) {
      return response
        .json()
        .catch(function () {
          return {};
        })
        .then(function (data) {
          return { status: response.status, data: data };
        });
    });
  }

  function trouble(text) {
    listMessage.textContent = text;
    listMessage.hidden = !text;
  }

  function act(method, path) {
    api(method, path).then(function (result) {
      if (result.status === 401) return lock("The key is missing or wrong.");
      if (result.status !== 200) trouble(result.data.error || "That did not work.");
      load();
    });
  }

  function card(review) {
    var node = p.reviewCard(review);
    var actions = p.el("div", "actions");
    if (review.status === "pending") {
      var approve = p.el("button", "button small", "SHOW IT");
      approve.type = "button";
      approve.addEventListener("click", function () {
        act("POST", "/api/admin/reviews/" + review.id + "/approve");
      });
      actions.appendChild(approve);
    }
    // Deleting cannot be undone, so it takes two presses.
    var remove = p.el("button", "button small quiet", "DELETE");
    remove.type = "button";
    var armed = false;
    remove.addEventListener("click", function () {
      if (!armed) {
        armed = true;
        remove.textContent = "REALLY DELETE?";
        remove.className = "button small danger";
        return;
      }
      act("DELETE", "/api/admin/reviews/" + review.id);
    });
    actions.appendChild(remove);
    node.appendChild(actions);
    return node;
  }

  function load() {
    api("GET", "/api/admin/reviews?status=" + showing).then(function (result) {
      if (result.status === 401) return lock("The key is missing or wrong.");
      if (result.status === 429) return trouble("Too many tries. Wait a minute.");
      if (result.status !== 200) return trouble("The reviews could not be loaded.");
      locked.hidden = true;
      open.hidden = false;
      heading.textContent = showing === "pending" ? "WAITING (" + result.data.count + ")" : "SHOWN (" + result.data.count + ")";
      list.textContent = "";
      if (result.data.reviews.length === 0) {
        list.appendChild(p.el("p", "dim", showing === "pending" ? "Nothing is waiting." : "Nothing is shown yet."));
      }
      result.data.reviews.forEach(function (review) {
        list.appendChild(card(review));
      });
    });
  }

  keyForm.addEventListener("submit", function (event) {
    event.preventDefault();
    remember(keyField.value.trim());
    trouble("");
    load();
  });
  document.getElementById("show-pending").addEventListener("click", function () {
    showing = "pending";
    trouble("");
    load();
  });
  document.getElementById("show-approved").addEventListener("click", function () {
    showing = "approved";
    trouble("");
    load();
  });
  document.getElementById("forget").addEventListener("click", function () {
    lock("");
  });

  if (key()) load();
})();
