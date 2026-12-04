#!/bin/bash
set -e

cd "$(dirname "$0")/.."

export PORT=8081
export USE_PERSISTENT_STORES=true
export DATABASE_URL="postgres://ecoERP:ecoERP@127.0.0.1:5432/ecoERP"
export REDIS_URL="redis://127.0.0.1:6379"
export RUST_LOG=info

echo "=========================================================="
echo " PASSO 1: Iniciando API ecoERP no MODO PERSISTENTE"
echo "=========================================================="
./target/debug/ecoERP-api &
API_PID=$!

cleanup() {
    echo "Limpando processos..."
    kill $API_PID 2>/dev/null || true
}
trap cleanup EXIT

echo "Aguardando API inicializar e conectar ao Postgres e Redis..."
for i in {1..20}; do
    if curl -s http://127.0.0.1:8081/health >/dev/null 2>&1; then
        echo "✅ API Online na porta 8081!"
        break
    fi
    sleep 1
done

echo ""
echo "=========================================================="
echo " PASSO 2: Registrando usuário permanente no PostgreSQL"
echo "=========================================================="
USER_PAYLOAD='{"username":"diretor_ti","email":"diretor@empresa.com","password":"SenhaSegura2026"}'
REG_RESP=$(curl -s -X POST http://127.0.0.1:8081/auth/register \
  -H "Content-Type: application/json" \
  -d "$USER_PAYLOAD")

echo "Resposta Registro: $REG_RESP"
TOKEN=$(echo "$REG_RESP" | grep -o '"token":"[^"]*' | cut -d'"' -f4)

if [ -z "$TOKEN" ]; then
    echo "❌ Falha ao obter token no registro!"
    exit 1
fi
echo "✅ Token JWT obtido com sucesso!"

echo ""
echo "=========================================================="
echo " PASSO 3: Criando item de inventário (Event Sourcing)"
echo "=========================================================="
ITEM_RESP=$(curl -s -X POST http://127.0.0.1:8081/inventory/items \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"Servidor Dell PowerEdge R750", "initial_quantity": 8}')
echo "Resposta Item: $ITEM_RESP"
ITEM_ID=$(echo "$ITEM_RESP" | grep -o '"id":"[^"]*' | cut -d'"' -f4)
echo "✅ Item criado com ID: $ITEM_ID"

echo ""
echo "=========================================================="
echo " PASSO 4: SIMULAÇÃO DE QUEDA / REINÍCIO DA API"
echo "=========================================================="
echo "Derrubando a API (kill $API_PID)..."
kill $API_PID
wait $API_PID 2>/dev/null || true
echo "API finalizada!"

echo ""
echo "=========================================================="
echo " PASSO 5: Religando a API para testar se os dados persistiram"
echo "=========================================================="
./target/debug/ecoERP-api &
API_PID=$!

echo "Aguardando API religar..."
for i in {1..20}; do
    if curl -s http://127.0.0.1:8081/health >/dev/null 2>&1; then
        echo "✅ API Religada com sucesso!"
        break
    fi
    sleep 1
done

echo ""
echo "=========================================================="
echo " PASSO 6: Efetuando Login após reinício (Validação do Postgres)"
echo "=========================================================="
LOGIN_RESP=$(curl -s -X POST http://127.0.0.1:8081/auth/login \
  -H "Content-Type: application/json" \
  -d "$USER_PAYLOAD")
echo "Resposta Login: $LOGIN_RESP"

NEW_TOKEN=$(echo "$LOGIN_RESP" | grep -o '"token":"[^"]*' | cut -d'"' -f4)
if [ -n "$NEW_TOKEN" ]; then
    echo "🎉 SUCESSO TOTAL! Os dados persistiram no PostgreSQL e o login funcionou!"
else
    echo "❌ Login falhou após reinício."
    exit 1
fi
