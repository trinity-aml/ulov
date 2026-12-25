package main

// Таблица net/url для gourl::Url (ulov-filedb): url.Parse, поля, String(),
// EscapedPath(), EscapedFragment() и адрес после замены схемы и хоста — так его
// строит /dev/fixselezenurls.
//
//	go run . urls ../../crates/filedb/tests/golden/urls.json

import (
	"errors"
	"net/url"
)

type urlCase struct {
	In        string `json:"in"`
	Err       string `json:"err,omitempty"`
	Scheme    string `json:"scheme"`
	Opaque    string `json:"opaque"`
	User      string `json:"user"`
	HasUser   bool   `json:"hasUser"`
	Host      string `json:"host"`
	Path      string `json:"path"`
	RawPath   string `json:"rawPath"`
	RawQuery  string `json:"rawQuery"`
	Fragment  string `json:"fragment"`
	RawFrag   string `json:"rawFragment"`
	ForceQ    bool   `json:"forceQuery"`
	OmitHost  bool   `json:"omitHost"`
	String    string `json:"string"`
	EscPath   string `json:"escapedPath"`
	EscFrag   string `json:"escapedFragment"`
	Rewritten string `json:"rewritten"`
}

var urlInputs = []string{
	"",
	"*",
	"http://selezen.top/relizy-ot-selezen/123-film.html",
	"HTTP://SELEZEN.TOP/relizy-ot-selezen/160-c.html",
	"https://use.selezen.club:443/relizy-ot-selezen/170-d.html",
	"http://selezen.top/relizy-ot-selezen/126-%D1%84%D0%B8%D0%BB%D1%8C%D0%BC.html?a=1&b=%20#frag%20x",
	"http://user:pw@selezen.top:8080/relizy-ot-selezen/128-q.html",
	"http://selezen.top/%zz/relizy-ot-selezen/129-bad.html",
	"http://user@host/p",
	"http://u%20ser:p%40w@host/p",
	"http://u ser@host/p",
	"http://a:b:c@host/",
	"http://us[er@host/",
	"http://user:p%zz@host/",
	"http://host/a%2Fb",
	"http://host/a%2fb",
	"http://host/a b",
	"http://host/путь?q=1#фраг",
	"http://host/%D1%84",
	"http://host/%d1%84",
	"http://host/%2e%2e/x",
	"http://host/x%",
	"http://host/x%2",
	"http://host/x?a=%zz",
	"http://host/x#%zz",
	"http://host/x#a#b",
	"http://host/x?",
	"http://host/x#",
	"http://host/x?#",
	"http://host/x?a=1;b=2",
	"http://host/x#a%20b",
	"http://host/x#a b",
	"http://host/x#a%2fb",
	"http://host/x#!$&'()*+,;=:@/?",
	"http://host/!$&'()*+,;=:@~",
	"http://host/x[y]",
	"http://host:8080",
	"http://host:",
	"http://host:/x",
	"http://host:port/x",
	"http://host:80:90/x",
	"http://ho st/x",
	"http://ho%41st/",
	"http://ho%C3%A9st/",
	"http://ho%25st/",
	"http://%41/",
	"http://hést/",
	"http://[::1]:80/x",
	"http://[::1]/x",
	"http://[fe80::1%25en0]/x",
	"http://[fe80::1%en0]/x",
	"http://[fe80::1%25%65n0]/x",
	"http://[::1/x",
	"http://[::1]x/",
	"http://[127.0.0.1]/",
	"http://[::ffff:127.0.0.1]/",
	"http://[v1.fe80::a+en1]/",
	"http://::1/x",
	"/relizy-ot-selezen/127-z.html",
	"relative/path",
	"relative:path",
	"./relative:path",
	"1http://x",
	"ht tp://x",
	"h-t.t+p://x/y",
	"//host/path",
	"///path",
	"mailto:user@example.com",
	"http:opaque",
	"http:opaque?q#f",
	"http:/path",
	"http:",
	"HTTP:",
	"postgres://a:b@host1:1,host2:2/db",
	"postgresql://host1:1,host2:2/db",
	"http://host/x\x7f",
	"http://host/x\ty",
	"http://host/\x00",
	"javascript:alert(1)",
	"magnet:?xt=urn:btih:abc&dn=x",
	"https://kinozal.tv/details.php?id=100",
	"http://host/%7e%7E",
	"http://host/a+b%2Bc",
	"http://host/a;b/c,d",
	"http://host/%e2%82%ac",
	"http://host/€",
	"http://host/%ff",
	"http://host/%F0%9F%98/x",
	"http://ho%ffst/",
	"http://host/x#%ff",
	"http://host/x?%ff",
	"http://u%ffser@host/",
	"http://host/%ff#%F0%9F%98",
	"http://host/x#frag%",
	"tel:+1-201-555-0123",
	"git+ssh://git@github.com:org/repo.git",
	"http://host/?q=a b",
	"http://host?q",
	"http://host#f",
	"http://@host/",
	"http://:@host/",
	"http://:pw@host/",
	"http://user:@host/",
}

func urls() []urlCase {
	out := []urlCase{}
	for _, in := range urlInputs {
		c := urlCase{In: in}
		u, err := url.Parse(in)
		if err != nil {
			var ue *url.Error
			if errors.As(err, &ue) {
				c.Err = ue.Err.Error()
			} else {
				c.Err = err.Error()
			}
			out = append(out, c)
			continue
		}
		c.Scheme, c.Opaque, c.Host, c.Path, c.RawPath = u.Scheme, u.Opaque, u.Host, u.Path, u.RawPath
		c.RawQuery, c.Fragment, c.RawFrag, c.ForceQ, c.OmitHost = u.RawQuery, u.Fragment, u.RawFragment, u.ForceQuery, u.OmitHost
		if u.User != nil {
			c.HasUser, c.User = true, u.User.String()
		}
		c.String, c.EscPath, c.EscFrag = u.String(), u.EscapedPath(), u.EscapedFragment()
		u.Scheme, u.Host = "https", "use.selezen.club"
		c.Rewritten = u.String()
		out = append(out, c)
	}
	return out
}
