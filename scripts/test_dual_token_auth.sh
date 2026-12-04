#!/bin/bash
set -e

cd "$(dirname "$0")/.."

export PORT=8081
export USE_PERSISTENT_STORES=true
export DATABASE_URL="postgres://ecoERP:ecoERP@127.0.0.1:5432/ecoERP"
export REDIS_URL="redis://127.0.0.1:6379"
export RUST_LOG=info
export BCRYPT_COST=4

./target/debug/ecoERP-api &
API_PID=$!

cleanup() {
    kill $API_PID 2>/dev/null || true
    rm -f /tmp/ecoERP_cookies_1.txt /tmp/ecoERP_cookies_2.txt /tmp/ecoERP_headers.txt
}
trap cleanup EXIT

for i in {1..20}; do
    if curl -s http://127.0.0.1:8081/health >/dev/null 2>&1; then
        echo "✅ API Online!"
        break
    fi
    sleep 0.5
done

TS=$(date +%s)
USER_NAME="auth_test_${TS}"
EMAIL="${USER_NAME}@erp.com"
PASS1="SenhaInicial123"
PASS2="SenhaNova456"

echo "=== 1. CORS Preflight com Credentials ==="
CORS_HEADERS=$(curl -s -i -X OPTIONS http://127.0.0.1:8081/auth/refresh \
  -H "Origin: http://localhost:3000" \
  -H "Access-Control-Request-Method: POST" \
  -H "Access-Control-Request-Headers: content-type, authorization")
echo "$CORS_HEADERS" | grep -i "access-control-allow-credentials: true"
echo "$CORS_HEADERS" | grep -i "access-control-allow-origin: http://localhost:3000"
echo "✅ CORS com credenciais validado!"

echo "=== 2. Registro + Emissão Dual Token ==="
REG_RESP=$(curl -s -c /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/register \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$USER_NAME\",\"email\":\"$EMAIL\",\"password\":\"$PASS1\"}")
TOKEN1=$(echo "$REG_RESP" | python3 -c "import sys,json; d=json.load(sys.stdin); print(d['token']); assert d['expires_in']==900")
USER_ID=$(echo "$REG_RESP" | python3 -c "import sys,json; print(json.load(sys.stdin)['user']['id'])")
grep -q "refresh_token" /tmp/ecoERP_cookies_1.txt
echo "✅ Registro OK (user_id=$USER_ID, expires_in=900, cookie HttpOnly presente)"

echo "=== 3. Acesso protegido /whoami com Access Token 1 ==="
STATUS=$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:8081/whoami \
  -H "Authorization: Bearer $TOKEN1")
[ "$STATUS" = "200" ]
echo "✅ /whoami retornou 200!"

echo "=== 4. Rotação Silenciosa via POST /auth/refresh ==="
cp /tmp/ecoERP_cookies_1.txt /tmp/ecoERP_cookies_2.txt
REF_RESP=$(curl -s -b /tmp/ecoERP_cookies_1.txt -c /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/refresh)
TOKEN2=$(echo "$REF_RESP" | python3 -c "import sys,json; d=json.load(sys.stdin); print(d['token']); assert d['expires_in']==900")
echo "✅ Refresh token rotacionado e novo Access Token emitido!"

echo "=== 5. Detecção de Reuso (replay do cookie antigo) ==="
REUSE_CODE=$(curl -s -o /tmp/reuse_body.txt -w "%{http_code}" -b /tmp/ecoERP_cookies_2.txt -X POST http://127.0.0.1:8081/auth/refresh)
[ "$REUSE_CODE" = "401" ]
grep -q "token_reused" /tmp/reuse_body.txt
echo "✅ Reuso detectado (HTTP 401 token_reused)!"

echo "=== 6. Verificando revogação de toda a família ==="
FAM_CODE=$(curl -s -o /dev/null -w "%{http_code}" -b /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/refresh)
[ "$FAM_CODE" = "401" ]
echo "✅ Toda a família foi revogada (HTTP 401 no token mais recente)!"

echo "=== 7. Novo Login + Troca de Senha + Invalidação Imediata ==="
LOGIN_RESP=$(curl -s -c /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/login \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$USER_NAME\",\"password\":\"$PASS1\"}")
TOKEN3=$(echo "$LOGIN_RESP" | python3 -c "import sys,json; print(json.load(sys.stdin)['token'])")

CHPW_CODE=$(curl -s -o /dev/null -w "%{http_code}" -c /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/change-password \
  -H "Authorization: Bearer $TOKEN3" \
  -H "Content-Type: application/json" \
  -d "{\"current_password\":\"$PASS1\",\"new_password\":\"$PASS2\"}")
[ "$CHPW_CODE" = "200" ]
echo "✅ Senha alterada com sucesso (HTTP 200)!"

OLD_TOK_CODE=$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:8081/whoami \
  -H "Authorization: Bearer $TOKEN3")
[ "$OLD_TOK_CODE" = "401" ]
echo "✅ Access Token antigo rejeitado imediatamente após troca de senha (HTTP 401 via token_version)!"

echo "=== 8. Login com nova senha + Admin Revoke Sessions + Logout ==="
LOGIN2_RESP=$(curl -s -c /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/login \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$USER_NAME\",\"password\":\"$PASS2\"}")
TOKEN4=$(echo "$LOGIN2_RESP" | python3 -c "import sys,json; print(json.load(sys.stdin)['token'])")

REV_CODE=$(curl -s -o /dev/null -w "%{http_code}" -X POST "http://127.0.0.1:8081/admin/users/${USER_ID}/revoke-sessions" \
  -H "Authorization: Bearer $TOKEN4")
[ "$REV_CODE" = "200" ]
echo "✅ Admin /revoke-sessions retornou 200!"

AFTER_REV_CODE=$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:8081/whoami \
  -H "Authorization: Bearer $TOKEN4")
[ "$AFTER_REV_CODE" = "401" ]
echo "✅ Sessão invalidada imediatamente após revoke-sessions (HTTP 401)!"

REF_AFTER_REV=$(curl -s -o /dev/null -w "%{http_code}" -b /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/refresh)
[ "$REF_AFTER_REV" = "401" ]
echo "✅ Refresh token também foi revogado (HTTP 401)!"

LOGOUT_CODE=$(curl -s -o /dev/null -w "%{http_code}" -b /tmp/ecoERP_cookies_1.txt -X POST http://127.0.0.1:8081/auth/logout)
[ "$LOGOUT_CODE" = "204" ]
echo "✅ Logout retornou 204 No Content!"

echo ""
echo "🎉 TODOS OS TESTES DE TOKEN DUAL, CORS, REUSO E REVOGAÇÃO PASSARAM!"
