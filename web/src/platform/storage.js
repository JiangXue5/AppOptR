      const TOK_KEY = "appopt_token";

      const TOK_RE = /^[0-9a-f]{32}$/;

      /*! pages js: overview */
      const ls = {
        get(k, d) {
          try {
            const v = localStorage.getItem(k);
            return v == null ? d : v;
          } catch (e) {
            return d;
          }
        },
        set(k, v) {
          try {
            localStorage.setItem(k, v);
          } catch (e) {}
        },
        del(k) {
          try {
            localStorage.removeItem(k);
          } catch (e) {}
        },
      };
